import { getContext, hasContext, setContext } from "svelte";

export type UndoCallback = () => boolean | void | Promise<boolean | void>;

export interface ToastStore {
  showToast: (message: string, undo?: UndoCallback) => void;
  dismissToast: () => void;
}

const TOAST_CONTEXT_KEY = Symbol("home-app:toast-context");

export function setToastContext(store: ToastStore): void {
  setContext(TOAST_CONTEXT_KEY, store);
}

export function useToast(): ToastStore {
  if (!hasContext(TOAST_CONTEXT_KEY)) {
    throw new Error("useToast must be used within a ToastProvider");
  }
  return getContext<ToastStore>(TOAST_CONTEXT_KEY);
}
