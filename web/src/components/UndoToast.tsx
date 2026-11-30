import type { JSX } from "@solidjs/web";
import {
  createContext,
  createSignal,
  onSettled,
  Show,
  useContext,
  type Accessor,
} from "solid-js";

export type UndoCallback = () => boolean | void | Promise<boolean | void>;

export interface ToastStore {
  showToast: (message: string, undo?: UndoCallback) => void;
  dismissToast: () => void;
}

interface ActiveToast {
  message: string;
  hasUndo: boolean;
}

interface InternalToastStore extends ToastStore {
  toast: Accessor<ActiveToast | null>;
  undoError: Accessor<string | null>;
  runUndo: () => Promise<void>;
  dismissUndoError: () => void;
  setPause: (kind: "hover" | "focus", active: boolean) => void;
}

const DEFAULT_TOAST_DURATION_MS = 6500;

const ToastContext = createContext<InternalToastStore>();

export function ToastProvider(props: { children: JSX.Element }) {
  const [toast, setToast] = createSignal<ActiveToast | null>(null);
  const [undoError, setUndoError] = createSignal<string | null>(null);

  let timer: ReturnType<typeof setTimeout> | null = null;
  let activeUndo: UndoCallback | undefined;
  let toastOpen = false;
  let pausedByHover = false;
  let pausedByFocus = false;
  let disposed = false;

  function clearTimer() {
    if (timer !== null) {
      clearTimeout(timer);
      timer = null;
    }
  }

  function scheduleDismiss() {
    clearTimer();
    if (disposed || !toastOpen || pausedByHover || pausedByFocus) return;
    timer = setTimeout(dismissToast, DEFAULT_TOAST_DURATION_MS);
  }

  function dismissToast() {
    clearTimer();
    toastOpen = false;
    pausedByHover = false;
    pausedByFocus = false;
    activeUndo = undefined;
    if (!disposed) setToast(null);
  }

  function dismissUndoError() {
    if (!disposed) setUndoError(null);
  }

  function setPause(kind: "hover" | "focus", active: boolean) {
    if (kind === "hover") pausedByHover = active;
    else pausedByFocus = active;
    if (pausedByHover || pausedByFocus) clearTimer();
    else scheduleDismiss();
  }

  function showToast(message: string, undo?: UndoCallback) {
    if (disposed) return;
    toastOpen = true;
    activeUndo = undo;
    setToast({ message, hasUndo: Boolean(undo) });
    scheduleDismiss();
  }

  async function runUndo() {
    const undo = activeUndo;
    if (!undo || disposed) return;
    dismissToast();
    setUndoError(null);
    try {
      const result = await undo();
      if (!disposed && result === false) {
        setUndoError("Could not undo last action.");
      }
    } catch (err) {
      if (!disposed) {
        const detail =
          err instanceof Error && err.message.trim() ? err.message.trim() : "";
        setUndoError(
          detail ? `Could not undo: ${detail}` : "Could not undo last action.",
        );
      }
    }
  }

  onSettled(() => () => {
    disposed = true;
    dismissToast();
  });

  const store: InternalToastStore = {
    showToast,
    dismissToast,
    toast,
    undoError,
    runUndo,
    dismissUndoError,
    setPause,
  };

  return <ToastContext value={store}>{props.children}</ToastContext>;
}

export function useToast(): ToastStore {
  return useContext(ToastContext);
}

export function UndoToast() {
  const store = useContext(ToastContext);

  return (
    <>
      <div class="sr-only" role="status" aria-live="polite" aria-atomic="true">
        {store.toast()?.message ?? ""}
      </div>
      <Show when={Boolean(store.toast() || store.undoError())}>
        <div class="toast toast-center toast-bottom z-40 pointer-events-none bottom-[calc(1rem+env(safe-area-inset-bottom))] max-w-[calc(100vw-2rem-env(safe-area-inset-left)-env(safe-area-inset-right))]">
          <Show when={store.undoError()}>
            {(err) => (
              <div
                class="alert alert-error shadow-lg pointer-events-auto"
                role="alert"
              >
                <span class="min-w-0">{err()}</span>
                <div class="flex items-center gap-1.5">
                  <button
                    type="button"
                    class="btn btn-ghost btn-sm btn-square text-error-content hover:bg-error-content/15"
                    aria-label="Dismiss undo error"
                    onClick={() => store.dismissUndoError()}
                  >
                    ×
                  </button>
                </div>
              </div>
            )}
          </Show>

          <Show when={store.toast()}>
            {(item) => (
              <div
                class="alert bg-neutral text-neutral-content border-neutral shadow-lg pointer-events-auto"
                onMouseEnter={() => store.setPause("hover", true)}
                onMouseLeave={() => store.setPause("hover", false)}
                onFocusIn={() => store.setPause("focus", true)}
                onFocusOut={(e) => {
                  const next = e.relatedTarget as Node | null;
                  if (!next || !e.currentTarget.contains(next)) {
                    store.setPause("focus", false);
                  }
                }}
              >
                <span class="min-w-0">{item().message}</span>
                <div class="flex items-center gap-1.5">
                  <Show when={item().hasUndo}>
                    <button
                      type="button"
                      class="btn btn-primary btn-sm"
                      onClick={() => void store.runUndo()}
                    >
                      Undo
                    </button>
                  </Show>
                  <button
                    type="button"
                    class="btn btn-ghost btn-sm btn-square text-neutral-content hover:bg-neutral-content/15"
                    aria-label="Dismiss notification"
                    onClick={() => store.dismissToast()}
                  >
                    ×
                  </button>
                </div>
              </div>
            )}
          </Show>
        </div>
      </Show>
    </>
  );
}
