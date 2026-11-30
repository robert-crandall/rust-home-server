import { render } from "@solidjs/web";
import { flush } from "solid-js";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  ToastProvider,
  UndoToast,
  useToast,
  type ToastStore,
} from "./UndoToast";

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
  flush();
}

describe("UndoToast", () => {
  let dispose: (() => void) | undefined;

  afterEach(() => {
    dispose?.();
    dispose = undefined;
    vi.useRealTimers();
  });

  function mountHarness() {
    const host = document.createElement("div");
    document.body.appendChild(host);
    let api!: ToastStore;

    function Probe() {
      api = useToast();
      return null;
    }

    dispose = render(
      () => (
        <ToastProvider>
          <Probe />
          <UndoToast />
        </ToastProvider>
      ),
      host,
    );
    flush();

    return { host, api };
  }

  function findButton(host: HTMLElement, textOrLabel: string): HTMLButtonElement | undefined {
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
    flush();
    expect(liveRegion?.textContent).toBe("Saved settings");
    expect(host.querySelector(".toast")?.textContent).toContain("Saved settings");
    expect(findButton(host, "Undo")).toBeUndefined();

    const undo = vi.fn(async () => true);
    api.showToast("Archived item", undo);
    flush();
    expect(liveRegion?.textContent).toBe("Archived item");
    expect(findButton(host, "Undo")).toBeDefined();

    vi.advanceTimersByTime(6499);
    flush();
    expect(host.querySelector(".toast")).not.toBeNull();

    vi.advanceTimersByTime(1);
    flush();
    expect(host.querySelector(".toast")).toBeNull();
    expect(liveRegion?.textContent).toBe("");
    expect(undo).not.toHaveBeenCalled();
  });

  it("pauses auto-dismiss while focus or hover is inside the toast and resumes after both clear", async () => {
    vi.useFakeTimers();
    const { host, api } = mountHarness();
    const undo = vi.fn(async () => true);

    api.showToast("Archived item", undo);
    flush();

    const toastCard = host.querySelector(".alert") as HTMLElement;
    const undoBtn = findButton(host, "Undo")!;
    const dismissBtn = findButton(host, "Dismiss notification")!;

    // Overlapping focus + hover keeps toast paused until both clear.
    undoBtn.focus();
    undoBtn.dispatchEvent(new FocusEvent("focusin", { bubbles: true }));
    toastCard.dispatchEvent(new MouseEvent("mouseenter", { bubbles: false }));
    vi.advanceTimersByTime(20_000);
    flush();
    expect(findButton(host, "Undo")).toBeDefined();

    // Moving focus between buttons inside the toast stays paused.
    undoBtn.dispatchEvent(
      new FocusEvent("focusout", { bubbles: true, relatedTarget: dismissBtn }),
    );
    vi.advanceTimersByTime(20_000);
    flush();
    expect(findButton(host, "Undo")).toBeDefined();

    // Leaving focus while still hovered keeps toast paused.
    dismissBtn.dispatchEvent(
      new FocusEvent("focusout", { bubbles: true, relatedTarget: null }),
    );
    vi.advanceTimersByTime(20_000);
    flush();
    expect(findButton(host, "Undo")).toBeDefined();

    // Leaving hover now resumes the 6500ms timer.
    toastCard.dispatchEvent(new MouseEvent("mouseleave", { bubbles: false }));
    vi.advanceTimersByTime(6499);
    flush();
    expect(findButton(host, "Undo")).toBeDefined();

    vi.advanceTimersByTime(1);
    flush();
    expect(host.querySelector(".toast")).toBeNull();
    expect(undo).not.toHaveBeenCalled();

    // Replacing an undoable toast while Undo is focused unpauses when Undo unmounts.
    api.showToast("Archived item", undo);
    flush();
    const undoBtn2 = findButton(host, "Undo")!;
    undoBtn2.focus();
    undoBtn2.dispatchEvent(new FocusEvent("focusin", { bubbles: true }));
    api.showToast("Saved changes");
    await flushMicrotasks();

    vi.advanceTimersByTime(6500);
    flush();
    expect(host.querySelector(".toast")).toBeNull();
  });

  it("re-announces consecutive identical toast messages through the live region", () => {
    vi.useFakeTimers();
    const { host, api } = mountHarness();
    const liveRegion = host.querySelector('[role="status"]');

    api.showToast("Deleted item");
    flush();
    expect(liveRegion?.textContent).toBe("Deleted item");

    api.showToast("Deleted item");
    flush();
    expect(liveRegion?.textContent).toBe("");

    vi.advanceTimersByTime(0);
    flush();
    expect(liveRegion?.textContent).toBe("Deleted item");
  });

  it("dismisses explicitly without invoking undo", () => {
    vi.useFakeTimers();
    const { host, api } = mountHarness();
    const undo = vi.fn(async () => true);

    api.showToast("Deleted item", undo);
    flush();

    findButton(host, "Dismiss notification")!.click();
    flush();
    expect(host.querySelector(".toast")).toBeNull();

    vi.advanceTimersByTime(10_000);
    flush();
    expect(undo).not.toHaveBeenCalled();
  });

  it("replaces an active toast with a fresh timer and invokes only the replacement undo", async () => {
    vi.useFakeTimers();
    const { host, api } = mountHarness();
    const firstUndo = vi.fn(async () => true);
    const secondUndo = vi.fn(async () => true);

    api.showToast("First action", firstUndo);
    flush();

    vi.advanceTimersByTime(5000);
    flush();

    api.showToast("Second action", secondUndo);
    flush();

    vi.advanceTimersByTime(2000);
    flush();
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
    flush();

    const undoBtn = findButton(host, "Undo")!;
    undoBtn.click();
    undoBtn.click();
    flush();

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
    flush();

    findButton(host, "Undo")!.click();
    flush();

    const newerUndo = vi.fn(async () => false);
    api.showToast("Deleted second item", newerUndo);
    flush();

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
    flush();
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
    flush();
    expect(vi.getTimerCount()).toBe(1);

    findButton(host, "Undo")!.click();
    flush();

    api.showToast("Second pending action");
    flush();
    expect(vi.getTimerCount()).toBe(1);

    dispose!();
    dispose = undefined;
    expect(vi.getTimerCount()).toBe(0);

    deferred.reject(new Error("network failed after logout"));
    await flushMicrotasks();
    expect(host.querySelector('[role="alert"]')).toBeNull();
    expect(host.querySelector(".toast")).toBeNull();
  });

  it("throws when useToast is called outside ToastProvider", () => {
    const host = document.createElement("div");
    document.body.appendChild(host);

    function Orphan() {
      useToast();
      return null;
    }

    expect(() => {
      dispose = render(() => <Orphan />, host);
    }).toThrow();
  });
});
