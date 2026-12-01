import type { JSX } from "@solidjs/web";
import {
  createContext,
  createEffect,
  createSignal,
  onSettled,
  useContext,
  type Accessor,
} from "solid-js";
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

const SYNCING_DEBOUNCE_MS = 250;

const OfflineContext = createContext<OfflineStore>();

// Optional module-level SW update hook wired by sw-register in production.
const swUpdateListeners = new Set<() => void>();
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
  swApplyUpdateFn = null;
  swUpdatePending = false;
}

export function OfflineProvider(props: {
  userId: string;
  verified: boolean;
  cfAccessExpired?: boolean;
  onRevalidate?: () => Promise<void>;
  onReconcileUncached?: (item: OutboxItem, response: Response) => Promise<void>;
  onUnauthorized?: () => void;
  onUserMismatch?: () => void;
  onCloudflareAccessExpired?: () => void;
  children: JSX.Element;
}) {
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

      const outbox = new OfflineOutbox(opened, {
        canSend: () => isVerified && !isCfAccessExpired,
        onSnapshot: (snap) => {
          if (gen === activeGeneration) applySnapshot(snap);
        },
        onItemSynced: (item, response) => {
          for (const cb of syncedListeners) {
            cb(item, response.clone());
          }
        },
        onItemDiscarded: (item) => {
          for (const cb of discardedListeners) {
            cb(item);
          }
        },
        onReconcileUncached: props.onReconcileUncached
          ? (item, response) => props.onReconcileUncached!(item, response)
          : undefined,
        onUnauthorized: () => {
          props.onUnauthorized?.();
        },
        onUserMismatch: () => {
          props.onUserMismatch?.();
        },
        onCloudflareAccessExpired: () => {
          props.onCloudflareAccessExpired?.();
        },
        onNetworkOffline: () => setOnline(false),
        onNetworkOnline: () => setOnline(true),
      });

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
        const fallbackOutbox = new OfflineOutbox(fallback, {
          canSend: () => isVerified && !isCfAccessExpired,
          onSnapshot: (snap) => {
            if (gen === activeGeneration) applySnapshot(snap);
          },
          onItemSynced: (item, response) => {
            for (const cb of syncedListeners) cb(item, response.clone());
          },
          onItemDiscarded: (item) => {
            for (const cb of discardedListeners) cb(item);
          },
          onReconcileUncached: props.onReconcileUncached
            ? (item, response) => props.onReconcileUncached!(item, response)
            : undefined,
          onUnauthorized: () => props.onUnauthorized?.(),
          onUserMismatch: () => props.onUserMismatch?.(),
          onCloudflareAccessExpired: () => props.onCloudflareAccessExpired?.(),
          onNetworkOffline: () => setOnline(false),
          onNetworkOnline: () => setOnline(true),
        });
        outboxInstance = fallbackOutbox;
        cacheInstance = new OfflineReadCache(fallback, () =>
          fallbackOutbox.getMutationSeq(),
        );
        setReady(true);
      }
    })();
  }

  createEffect(
    () => props.userId,
    (userId) => {
      startForUser(userId);
    },
  );

  createEffect(
    () => ({ verified: props.verified, cfExpired: Boolean(props.cfAccessExpired) }),
    (state) => {
      isVerified = state.verified;
      isCfAccessExpired = state.cfExpired;
      if (state.verified && !state.cfExpired && outboxInstance) {
        outboxInstance.resumeAfterAuth(false);
        if (outboxInstance.getSnapshot().pendingCount > 0) {
          void outboxInstance.flush();
        }
      }
    },
  );

  onSettled(() => {
    const unsubscribeSw = subscribeSwUpdate(() => setSwUpdateReady(true));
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
      if (document.visibilityState === "visible" && isVerified && !isCfAccessExpired) {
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
      window.removeEventListener("online", onOnline);
      window.removeEventListener("offline", onOffline);
      document.removeEventListener("visibilitychange", onVisibility);
      window.removeEventListener("pageshow", onPageShow);
      teardownInstances();
    };
  });

  async function ensureOutbox(): Promise<OfflineOutbox> {
    const gen = activeGeneration;
    if (initPromise) await initPromise;
    if (gen !== activeGeneration || !outboxInstance) {
      throw new Error("Offline outbox is not initialized");
    }
    return outboxInstance;
  }

  const store: OfflineStore = {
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
      const outbox = await ensureOutbox();
      if (isVerified && !isCfAccessExpired) {
        return outbox.enqueueAndFlush(input);
      }
      return outbox.enqueue(input);
    },
    flush: async () => {
      const outbox = await ensureOutbox();
      if (!isVerified && !isCfAccessExpired) {
        await props.onRevalidate?.();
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
  };

  return <OfflineContext value={store}>{props.children}</OfflineContext>;
}

export function useOffline(): OfflineStore {
  const store = useContext(OfflineContext);
  if (!store) {
    throw new Error("useOffline must be used inside <OfflineProvider>");
  }
  return store;
}
