import { getContext, setContext } from "svelte";
import { createSignal, type Accessor } from "../reactive.svelte";
import { OfflineReadCache } from "./cache";
import {
  OfflineOutbox,
  type AuthPauseReason,
  type EnqueueMutationInput,
  type OutboxSnapshot,
} from "./outbox";
import {
  getMemoryOutboxCount,
  MemoryOfflineStorage,
  openOfflineStorage,
  type OfflineStorage,
  type OutboxItem,
} from "./storage";

export interface OfflineStore {
  ready: Accessor<boolean>;
  online: Accessor<boolean>;
  degradedStorage: Accessor<boolean>;
  syncing: Accessor<boolean>;
  showSyncing: Accessor<boolean>;
  pendingCount: Accessor<number>;
  attentionCount: Accessor<number>;
  items: Accessor<OutboxItem[]>;
  lastSyncedAt: Accessor<number | null>;
  authPaused: Accessor<AuthPauseReason>;
  swUpdateReady: Accessor<boolean>;
  cache: () => OfflineReadCache | null;
  outbox: () => OfflineOutbox | null;
  markOffline: () => void;
  markOnline: () => void;
  enqueue: (input: EnqueueMutationInput) => Promise<OutboxItem>;
  flush: () => Promise<void>;
  retryItem: (id: string) => Promise<void>;
  discardItem: (id: string) => Promise<void>;
  onItemSynced: (cb: (item: OutboxItem, response: Response) => void) => () => void;
  onItemDiscarded: (cb: (item: OutboxItem) => void) => () => void;
  applySwUpdate: () => void;
}

export interface OfflineStoreCallbacks {
  getOnRevalidate?: () => (() => Promise<void>) | undefined;
  getOnReconcileUncached?: () =>
    | ((item: OutboxItem, response: Response) => Promise<void>)
    | undefined;
  getOnUnauthorized?: () => (() => void) | undefined;
  getOnUserMismatch?: () => (() => void) | undefined;
  getOnCloudflareAccessExpired?: () => (() => void) | undefined;
}

export interface ManagedOfflineStore extends OfflineStore {
  startForUser: (userId: string) => void;
  setAuthState: (verified: boolean, cfExpired: boolean) => void;
  attachListeners: () => () => void;
}

const SYNCING_DEBOUNCE_MS = 250;
const OFFLINE_CONTEXT_KEY = Symbol("home-app:offline-context");

// Optional module-level SW update hook wired by sw-register in production.
const swUpdateListeners = new Set<() => void>();
const swAutoReloadVetoes = new Set<() => boolean>();
let swApplyUpdateFn: (() => void) | null = null;
let swUpdatePending = false;

export function notifySwUpdateReady(applyFn: () => void): void {
  swApplyUpdateFn = applyFn;
  swUpdatePending = true;
  for (const listener of swUpdateListeners) {
    listener();
  }
}

export function subscribeSwUpdate(listener: () => void): () => void {
  swUpdateListeners.add(listener);
  return () => swUpdateListeners.delete(listener);
}

export function isSwUpdateReady(): boolean {
  return swUpdatePending;
}

export function registerSwAutoReloadVeto(isBlocked: () => boolean): () => void {
  swAutoReloadVetoes.add(isBlocked);
  return () => swAutoReloadVetoes.delete(isBlocked);
}

export function hasSwAutoReloadVeto(): boolean {
  for (const veto of swAutoReloadVetoes) {
    try {
      if (veto()) return true;
    } catch {
      return true;
    }
  }
  return false;
}

export function confirmDiscardInMemoryOutbox(action = "Continuing"): boolean {
  const inMemoryCount = getMemoryOutboxCount();
  if (inMemoryCount <= 0) return true;
  return (
    typeof window !== "undefined" &&
    typeof window.confirm === "function" &&
    window.confirm(
      `${action} will discard ${inMemoryCount} unsynced ${inMemoryCount === 1 ? "change" : "changes"} held only in temporary memory. Continue?`,
    )
  );
}

export function triggerSwUpdate(): boolean {
  if (!swApplyUpdateFn) return false;
  if (!confirmDiscardInMemoryOutbox("Reloading now")) return false;
  swApplyUpdateFn();
  return true;
}

export function resetSwUpdateStateForTests(): void {
  swUpdateListeners.clear();
  swAutoReloadVetoes.clear();
  swApplyUpdateFn = null;
  swUpdatePending = false;
}

export function createOfflineStore(
  callbacks: OfflineStoreCallbacks = {},
): ManagedOfflineStore {
  const initialOnline =
    typeof navigator !== "undefined" && typeof navigator.onLine === "boolean"
      ? navigator.onLine
      : true;

  const [ready, setReady] = createSignal(false);
  const [online, setOnline] = createSignal(initialOnline);
  const [degradedStorage, setDegradedStorage] = createSignal(false);
  const [syncing, setSyncing] = createSignal(false);
  const [showSyncing, setShowSyncing] = createSignal(false);
  const [items, setItems] = createSignal<OutboxItem[]>([]);
  const [pendingCount, setPendingCount] = createSignal(0);
  const [attentionCount, setAttentionCount] = createSignal(0);
  const [lastSyncedAt, setLastSyncedAt] = createSignal<number | null>(null);
  const [authPaused, setAuthPaused] = createSignal<AuthPauseReason>(null);
  const [swUpdateReady, setSwUpdateReady] = createSignal(swUpdatePending);

  let storage: OfflineStorage | null = null;
  let cacheInstance: OfflineReadCache | null = null;
  let outboxInstance: OfflineOutbox | null = null;
  let initPromise: Promise<void> | null = null;
  let syncingTimer: ReturnType<typeof setTimeout> | null = null;
  let activeGeneration = 0;
  let isVerified = false;
  let isCfAccessExpired = false;

  const syncedListeners = new Set<(item: OutboxItem, response: Response) => void>();
  const discardedListeners = new Set<(item: OutboxItem) => void>();

  function clearSyncingTimer() {
    if (syncingTimer !== null) {
      clearTimeout(syncingTimer);
      syncingTimer = null;
    }
  }

  function applySnapshot(snapshot: OutboxSnapshot) {
    setItems(snapshot.items);
    setPendingCount(snapshot.pendingCount);
    setAttentionCount(snapshot.attentionCount);
    setLastSyncedAt(snapshot.lastSyncedAt);
    setAuthPaused(snapshot.authPaused);
    setSyncing(snapshot.syncing);

    if (snapshot.syncing) {
      if (syncingTimer === null && !showSyncing()) {
        syncingTimer = setTimeout(() => {
          syncingTimer = null;
          if (syncing()) setShowSyncing(true);
        }, SYNCING_DEBOUNCE_MS);
      }
    } else {
      clearSyncingTimer();
      setShowSyncing(false);
    }
  }

  function teardownInstances() {
    clearSyncingTimer();
    cacheInstance?.dispose();
    cacheInstance = null;
    outboxInstance?.destroy();
    outboxInstance = null;
    storage?.close();
    storage = null;
  }

  function createOutboxForStorage(
    opened: OfflineStorage,
    gen: number,
  ): OfflineOutbox {
    return new OfflineOutbox(opened, {
      canSend: () => gen === activeGeneration && isVerified && !isCfAccessExpired,
      onSnapshot: (snap) => {
        if (gen === activeGeneration) applySnapshot(snap);
      },
      onItemSynced: (item, response) => {
        if (gen !== activeGeneration) return;
        for (const cb of syncedListeners) {
          cb(item, response.clone());
        }
      },
      onItemDiscarded: (item) => {
        if (gen !== activeGeneration) return;
        for (const cb of discardedListeners) {
          cb(item);
        }
      },
      onReconcileUncached: callbacks.getOnReconcileUncached?.()
        ? (item, response) => {
            if (gen !== activeGeneration) {
              return Promise.reject(new Error("Offline outbox is no longer active"));
            }
            const cb = callbacks.getOnReconcileUncached?.();
            if (!cb) {
              return Promise.reject(
                new Error("onReconcileUncached callback is unavailable"),
              );
            }
            return cb(item, response);
          }
        : undefined,
      onUnauthorized: () => {
        if (gen === activeGeneration) callbacks.getOnUnauthorized?.()?.();
      },
      onUserMismatch: () => {
        if (gen === activeGeneration) callbacks.getOnUserMismatch?.()?.();
      },
      onCloudflareAccessExpired: () => {
        if (gen === activeGeneration) {
          callbacks.getOnCloudflareAccessExpired?.()?.();
        }
      },
      onNetworkOffline: () => {
        if (gen === activeGeneration) setOnline(false);
      },
      onNetworkOnline: () => {
        if (gen === activeGeneration) setOnline(true);
      },
    });
  }

  function startForUser(userId: string) {
    const gen = ++activeGeneration;
    teardownInstances();
    setReady(false);
    setItems([]);
    setPendingCount(0);
    setAttentionCount(0);
    setAuthPaused(null);
    setSyncing(false);
    setShowSyncing(false);

    initPromise = (async () => {
      const opened = await openOfflineStorage(userId);
      if (gen !== activeGeneration) {
        opened.close();
        return;
      }
      storage = opened;
      setDegradedStorage(opened.degraded);

      const outbox = createOutboxForStorage(opened, gen);
      const cache = new OfflineReadCache(opened, () => outbox.getMutationSeq());
      outboxInstance = outbox;
      cacheInstance = cache;

      try {
        const snap = await outbox.init();
        if (gen !== activeGeneration) {
          outbox.destroy();
          opened.close();
          return;
        }
        applySnapshot(snap);
        setReady(true);

        if (snap.pendingCount > 0 && isVerified && !isCfAccessExpired) {
          void outbox.flush();
        }
      } catch {
        if (gen !== activeGeneration) {
          outbox.destroy();
          opened.close();
          return;
        }
        outbox.destroy();
        opened.close();
        const fallback = new MemoryOfflineStorage(userId, true);
        storage = fallback;
        setDegradedStorage(true);
        const fallbackOutbox = createOutboxForStorage(fallback, gen);
        outboxInstance = fallbackOutbox;
        cacheInstance = new OfflineReadCache(fallback, () =>
          fallbackOutbox.getMutationSeq(),
        );
        setReady(true);
      }
    })();
  }

  function setAuthState(verified: boolean, cfExpired: boolean) {
    isVerified = verified;
    isCfAccessExpired = cfExpired;
    if (verified && !cfExpired && outboxInstance) {
      outboxInstance.resumeAfterAuth(false);
      if (outboxInstance.getSnapshot().pendingCount > 0) {
        void outboxInstance.flush();
      }
    }
  }

  function attachListeners(): () => void {
    const unsubscribeSw = subscribeSwUpdate(() => setSwUpdateReady(true));
    const unregisterVeto = registerSwAutoReloadVeto(
      () =>
        syncing() ||
        (online() && isVerified && !isCfAccessExpired && pendingCount() > 0),
    );
    if (swUpdatePending) {
      setSwUpdateReady(true);
    }

    const onOnline = () => {
      setOnline(true);
      if (isVerified && !isCfAccessExpired) {
        outboxInstance?.resumeAfterAuth();
        void outboxInstance?.flush();
      }
    };
    const onOffline = () => {
      setOnline(false);
    };
    const onVisibility = () => {
      if (
        document.visibilityState === "visible" &&
        isVerified &&
        !isCfAccessExpired
      ) {
        void outboxInstance?.flush();
      }
    };
    const onPageShow = (event: PageTransitionEvent) => {
      if (event.persisted && isVerified && !isCfAccessExpired) {
        void outboxInstance?.flush();
      }
    };

    window.addEventListener("online", onOnline);
    window.addEventListener("offline", onOffline);
    document.addEventListener("visibilitychange", onVisibility);
    window.addEventListener("pageshow", onPageShow);

    return () => {
      activeGeneration += 1;
      unsubscribeSw();
      unregisterVeto();
      window.removeEventListener("online", onOnline);
      window.removeEventListener("offline", onOffline);
      document.removeEventListener("visibilitychange", onVisibility);
      window.removeEventListener("pageshow", onPageShow);
      teardownInstances();
    };
  }

  async function ensureOutbox(): Promise<OfflineOutbox> {
    const gen = activeGeneration;
    if (initPromise) await initPromise;
    if (gen !== activeGeneration || !outboxInstance) {
      throw new Error("Offline outbox is not initialized");
    }
    return outboxInstance;
  }

  return {
    ready,
    online,
    degradedStorage,
    syncing,
    showSyncing,
    pendingCount,
    attentionCount,
    items,
    lastSyncedAt,
    authPaused,
    swUpdateReady,
    cache: () => cacheInstance,
    outbox: () => outboxInstance,
    markOffline: () => setOnline(false),
    markOnline: () => setOnline(true),
    enqueue: async (input) => {
      const releaseVeto = registerSwAutoReloadVeto(() => true);
      try {
        const outbox = await ensureOutbox();
        if (isVerified && !isCfAccessExpired) {
          return await outbox.enqueueAndFlush(input);
        }
        return await outbox.enqueue(input);
      } finally {
        releaseVeto();
      }
    },
    flush: async () => {
      const outbox = await ensureOutbox();
      if (!isVerified && !isCfAccessExpired) {
        await callbacks.getOnRevalidate?.()?.();
        return;
      }
      if (!isVerified || isCfAccessExpired) return;
      await outbox.flush();
    },
    retryItem: async (id) => {
      const outbox = await ensureOutbox();
      await outbox.retryItem(id);
    },
    discardItem: async (id) => {
      const outbox = await ensureOutbox();
      await outbox.discardItem(id);
    },
    onItemSynced: (cb) => {
      syncedListeners.add(cb);
      return () => syncedListeners.delete(cb);
    },
    onItemDiscarded: (cb) => {
      discardedListeners.add(cb);
      return () => discardedListeners.delete(cb);
    },
    applySwUpdate: () => {
      triggerSwUpdate();
    },
    startForUser,
    setAuthState,
    attachListeners,
  };
}

export function setOfflineContext(store: OfflineStore): void {
  setContext(OFFLINE_CONTEXT_KEY, store);
}

export function useOffline(): OfflineStore {
  const store = getContext<OfflineStore | undefined>(OFFLINE_CONTEXT_KEY);
  if (!store) {
    throw new Error("useOffline must be used inside <OfflineProvider>");
  }
  return store;
}
