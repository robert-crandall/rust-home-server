import { untrack } from "svelte";

export type Accessor<T> = () => T;

export type Setter<T> = (next: T | ((prev: T) => T)) => T;

/**
 * Svelte 5 `$state.raw`-backed signal.
 * Uses `$state.raw` so immutable API payloads, offline cache snapshots, and
 * cross-tab BroadcastChannel messages are never wrapped in deep proxies that
 * fail `structuredClone` / IndexedDB `put` with `DataCloneError`.
 */
export function createSignal<T>(initial: T): [Accessor<T>, Setter<T>] {
  let value = $state.raw<T>(initial);
  const get: Accessor<T> = () => value;
  const set: Setter<T> = (next) => {
    const resolved =
      typeof next === "function"
        ? (next as (prev: T) => T)(untrack(() => value))
        : next;
    value = resolved;
    return resolved;
  };
  return [get, set];
}
