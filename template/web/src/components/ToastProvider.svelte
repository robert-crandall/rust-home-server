<script lang="ts">
  import { onMount, tick, type Snippet } from "svelte";
  import {
    setToastContext,
    type ToastStore,
    type UndoCallback,
  } from "../lib/toast.svelte";

  interface ActiveToast {
    message: string;
    hasUndo: boolean;
  }

  const DEFAULT_TOAST_DURATION_MS = 6500;

  let { children }: { children?: Snippet } = $props();

  let toast = $state.raw<ActiveToast | null>(null);
  let announcement = $state("");
  let undoError = $state<string | null>(null);

  let timer: ReturnType<typeof setTimeout> | null = null;
  let announceTimer: ReturnType<typeof setTimeout> | null = null;
  let activeUndo: UndoCallback | undefined;
  let toastEl = $state<HTMLDivElement | undefined>(undefined);
  let toastOpen = false;
  let pausedByHover = false;
  let pausedByFocus = false;
  let disposed = false;
  let lastAnnouncement = "";

  function clearTimer() {
    if (timer !== null) {
      clearTimeout(timer);
      timer = null;
    }
  }

  function clearAnnounceTimer() {
    if (announceTimer !== null) {
      clearTimeout(announceTimer);
      announceTimer = null;
    }
  }

  function scheduleDismiss() {
    clearTimer();
    if (disposed || !toastOpen || pausedByHover || pausedByFocus) return;
    timer = setTimeout(dismissToast, DEFAULT_TOAST_DURATION_MS);
  }

  function dismissToast() {
    clearTimer();
    clearAnnounceTimer();
    toastOpen = false;
    pausedByHover = false;
    pausedByFocus = false;
    activeUndo = undefined;
    lastAnnouncement = "";
    if (!disposed) {
      toast = null;
      announcement = "";
    }
  }

  function dismissUndoError() {
    if (!disposed) undoError = null;
  }

  function setPause(kind: "hover" | "focus", active: boolean) {
    if (kind === "hover") pausedByHover = active;
    else pausedByFocus = active;
    if (pausedByHover || pausedByFocus) clearTimer();
    else scheduleDismiss();
  }

  function showToast(message: string, undo?: UndoCallback) {
    if (disposed) return;
    clearAnnounceTimer();
    toastOpen = true;
    activeUndo = undo;
    toast = { message, hasUndo: Boolean(undo) };
    if (message === lastAnnouncement) {
      announcement = "";
      announceTimer = setTimeout(() => {
        announceTimer = null;
        if (!disposed && toastOpen) announcement = message;
      }, 0);
    } else {
      lastAnnouncement = message;
      announcement = message;
    }
    if (pausedByFocus) {
      void tick().then(() => {
        if (!disposed && toastOpen && pausedByFocus) {
          const active =
            typeof document !== "undefined" ? document.activeElement : null;
          if (!toastEl || !active || !toastEl.contains(active)) {
            setPause("focus", false);
          }
        }
      });
    }
    scheduleDismiss();
  }

  async function runUndo() {
    const undo = activeUndo;
    if (!undo || disposed) return;
    dismissToast();
    undoError = null;
    try {
      const result = await undo();
      if (!disposed && result === false) {
        undoError = "Could not undo last action.";
      }
    } catch (err) {
      if (!disposed) {
        const detail =
          err instanceof Error && err.message.trim() ? err.message.trim() : "";
        undoError = detail
          ? `Could not undo: ${detail}`
          : "Could not undo last action.";
      }
    }
  }

  const store: ToastStore = {
    showToast,
    dismissToast,
  };
  setToastContext(store);

  onMount(() => () => {
    disposed = true;
    toastEl = undefined;
    dismissToast();
  });
</script>

{@render children?.()}

<div class="sr-only" role="status" aria-live="polite" aria-atomic="true">
  {announcement}
</div>

{#if toast || undoError}
  <div
    class="toast toast-center toast-bottom z-40 pointer-events-none bottom-[calc(1rem+env(safe-area-inset-bottom))] max-w-[calc(100vw-2rem-env(safe-area-inset-left)-env(safe-area-inset-right))]"
  >
    {#if undoError}
      <div
        class="alert alert-error shadow-lg pointer-events-auto"
        role="alert"
      >
        <span class="min-w-0">{undoError}</span>
        <div class="flex items-center gap-1.5">
          <button
            type="button"
            class="btn btn-ghost btn-sm btn-square text-error-content hover:bg-error-content/15"
            aria-label="Dismiss undo error"
            onclick={() => dismissUndoError()}
          >
            ×
          </button>
        </div>
      </div>
    {/if}

    {#if toast}
      <!-- svelte-ignore a11y_no_static_element_interactions -->
      <div
        bind:this={toastEl}
        class="alert bg-neutral text-neutral-content border-neutral shadow-lg pointer-events-auto"
        onmouseenter={() => setPause("hover", true)}
        onmouseleave={() => setPause("hover", false)}
        onfocusin={() => setPause("focus", true)}
        onfocusout={(e) => {
          const next = e.relatedTarget as Node | null;
          if (!next || !e.currentTarget.contains(next)) {
            setPause("focus", false);
          }
        }}
      >
        <span class="min-w-0">{toast.message}</span>
        <div class="flex items-center gap-1.5">
          {#if toast.hasUndo}
            <button
              type="button"
              class="btn btn-primary btn-sm"
              onclick={() => void runUndo()}
            >
              Undo
            </button>
          {/if}
          <button
            type="button"
            class="btn btn-ghost btn-sm btn-square text-neutral-content hover:bg-neutral-content/15"
            aria-label="Dismiss notification"
            onclick={() => dismissToast()}
          >
            ×
          </button>
        </div>
      </div>
    {/if}
  </div>
{/if}
