import { isCloudflareAccessRedirect } from "../api/client";
import {
  cloneSerializable,
  generateIdempotencyKey,
  type OfflineStorage,
  type OutboxItem,
  type OutboxMethod,
} from "./storage";

export type AuthPauseReason = null | "unauthorized" | "cf_access";

export interface EnqueueMutationInput {
  lane?: string;
  method: OutboxMethod;
  path: string;
  body?: unknown;
  label: string;
}

export interface OutboxSnapshot {
  items: OutboxItem[];
  syncing: boolean;
  authPaused: AuthPauseReason;
  lastSyncedAt: number | null;
  pendingCount: number;
  attentionCount: number;
}

export interface OutboxCallbacks {
  onSnapshot?: (snapshot: OutboxSnapshot) => void;
  onItemSynced?: (item: OutboxItem, response: Response) => void;
  onItemDiscarded?: (item: OutboxItem) => void;
  onUnauthorized?: () => void;
  onCloudflareAccessExpired?: () => void;
  onNetworkOffline?: () => void;
  onNetworkOnline?: () => void;
  fetchImpl?: (input: RequestInfo | URL, init?: RequestInit) => Promise<Response>;
}

const MAX_BACKOFF_MS = 60_000;
const MAX_RETRY_AFTER_MS = 600_000;
const BASE_BACKOFF_MS = 1_000;
const SYNC_LEASE_MS = 15_000;

function parseRetryAfterMs(header: string | null): number | null {
  if (!header) return null;
  const seconds = Number(header.trim());
  if (Number.isFinite(seconds) && seconds >= 0) {
    return Math.min(MAX_RETRY_AFTER_MS, Math.round(seconds * 1000));
  }
  const dateMs = Date.parse(header);
  if (Number.isFinite(dateMs)) {
    return Math.min(MAX_RETRY_AFTER_MS, Math.max(0, dateMs - Date.now()));
  }
  return null;
}

function computeBackoffMs(attempts: number, retryAfter: string | null): number {
  const serverDelay = parseRetryAfterMs(retryAfter);
  if (serverDelay !== null) return serverDelay;
  const exp = Math.min(MAX_BACKOFF_MS, BASE_BACKOFF_MS * 2 ** Math.max(0, attempts - 1));
  const jitter = Math.round(exp * 0.2 * Math.random());
  return Math.min(MAX_BACKOFF_MS, exp + jitter);
}

async function readErrorMessage(response: Response): Promise<string> {
  try {
    const contentType = response.headers.get("content-type") ?? "";
    if (contentType.includes("application/json")) {
      const parsed = (await response.clone().json()) as { error?: unknown };
      if (typeof parsed?.error === "string" && parsed.error.trim()) {
        return parsed.error.trim();
      }
    }
  } catch {
    // Fall back to status text below.
  }
  return response.statusText || `HTTP ${response.status}`;
}

export class OfflineOutbox {
  private storage: OfflineStorage;
  private callbacks: OutboxCallbacks;
  private items: OutboxItem[] = [];
  private mutationSeq = 0;
  private syncing = false;
  private authPaused: AuthPauseReason = null;
  private lastSyncedAt: number | null = null;
  private activeFlush: Promise<void> | null = null;
  private flushAgain = false;
  private abortController: AbortController | null = null;
  private retryTimer: ReturnType<typeof setTimeout> | null = null;
  private channel: BroadcastChannel | null = null;
  private destroyed = false;

  constructor(storage: OfflineStorage, callbacks: OutboxCallbacks = {}) {
    this.storage = storage;
    this.callbacks = callbacks;

    if (typeof BroadcastChannel !== "undefined") {
      try {
        this.channel = new BroadcastChannel(
          `rust-home-server:outbox:${this.storage.userId}`,
        );
        this.channel.onmessage = () => {
          if (!this.destroyed) {
            void this.reloadFromStorage();
          }
        };
      } catch {
        this.channel = null;
      }
    }
  }

  getMutationSeq(): number {
    return this.mutationSeq;
  }

  bumpMutationSeq(): number {
    this.mutationSeq += 1;
    return this.mutationSeq;
  }

  getSnapshot(): OutboxSnapshot {
    const items = this.items.map((item) => cloneSerializable(item));
    const pendingCount = items.filter(
      (i) => i.status === "pending" || i.status === "syncing",
    ).length;
    const attentionCount = items.filter(
      (i) => i.status === "conflict" || i.status === "failed",
    ).length;
    return {
      items,
      syncing: this.syncing,
      authPaused: this.authPaused,
      lastSyncedAt: this.lastSyncedAt,
      pendingCount,
      attentionCount,
    };
  }

  hasPendingForLane(lane: string): boolean {
    return this.items.some((item) => item.lane === lane);
  }

  private emit() {
    this.callbacks.onSnapshot?.(this.getSnapshot());
  }

  private broadcast() {
    try {
      this.channel?.postMessage({ type: "outbox_changed" });
    } catch {
      // BroadcastChannel is best-effort across tabs.
    }
  }

  private clearRetryTimer() {
    if (this.retryTimer !== null) {
      clearTimeout(this.retryTimer);
      this.retryTimer = null;
    }
  }

  private scheduleRetry(delayMs: number) {
    this.clearRetryTimer();
    if (this.destroyed) return;
    this.retryTimer = setTimeout(() => {
      this.retryTimer = null;
      if (!this.destroyed && !this.authPaused) {
        void this.flush();
      }
    }, delayMs);
  }

  async init(): Promise<OutboxSnapshot> {
    await this.reloadFromStorage(true);
    return this.getSnapshot();
  }

  async reloadFromStorage(recoverStuckSyncing = false): Promise<void> {
    const loaded = await this.storage.listOutbox();
    if (this.destroyed) return;
    const now = Date.now();
    for (const item of loaded) {
      const leaseExpired =
        item.syncLeaseUntil === undefined || item.syncLeaseUntil <= now;
      if (item.status === "syncing" && (recoverStuckSyncing || leaseExpired)) {
        item.status = "pending";
        item.syncLeaseUntil = undefined;
        await this.storage.putOutbox(item);
        if (this.destroyed) return;
      }
    }
    this.items = loaded;
    this.emit();
  }

  resumeAfterAuth(flushNow = true): void {
    if (this.authPaused !== null) {
      this.authPaused = null;
      this.emit();
      if (flushNow) {
        void this.flush();
      }
    }
  }

  async enqueue(input: EnqueueMutationInput): Promise<OutboxItem> {
    const now = Date.now();
    const item = await this.storage.appendOutbox({
      id: generateIdempotencyKey(),
      lane: input.lane ?? "global",
      method: input.method,
      path: input.path,
      body: input.body === undefined ? undefined : cloneSerializable(input.body),
      label: input.label,
      idempotencyKey: generateIdempotencyKey(),
      status: "pending",
      attempts: 0,
      createdAt: now,
      updatedAt: now,
    });

    if (this.destroyed) return cloneSerializable(item);
    this.bumpMutationSeq();
    this.items = [...this.items, item].sort(
      (a, b) => a.seq - b.seq || a.createdAt - b.createdAt,
    );
    this.emit();
    this.broadcast();
    return cloneSerializable(item);
  }

  async enqueueAndFlush(input: EnqueueMutationInput): Promise<OutboxItem> {
    const item = await this.enqueue(input);
    void this.flush();
    return item;
  }

  async retryItem(id: string): Promise<void> {
    const idx = this.items.findIndex((i) => i.id === id);
    if (idx === -1) return;
    const updated: OutboxItem = {
      ...this.items[idx],
      // Mint a fresh idempotency key so a deliberate user retry executes anew
      // instead of replaying a cached 409/4xx response from the server.
      idempotencyKey: generateIdempotencyKey(),
      status: "pending",
      error: undefined,
      httpStatus: undefined,
      attempts: 0,
      updatedAt: Date.now(),
    };
    await this.storage.putOutbox(updated);
    this.items = this.items.map((i) => (i.id === id ? updated : i));
    this.authPaused = null;
    this.emit();
    this.broadcast();
    await this.flush();
  }

  async discardItem(id: string): Promise<void> {
    const existing = this.items.find((i) => i.id === id);
    if (!existing) return;
    await this.storage.deleteOutbox(id);
    this.bumpMutationSeq();
    this.items = this.items.filter((i) => i.id !== id);
    this.emit();
    this.broadcast();
    this.callbacks.onItemDiscarded?.(cloneSerializable(existing));
    if (this.items.some((i) => i.status === "pending") && !this.authPaused) {
      void this.flush();
    }
  }

  async clear(): Promise<void> {
    this.clearRetryTimer();
    await this.storage.clearOutbox();
    this.items = [];
    this.authPaused = null;
    this.emit();
    this.broadcast();
  }

  async flush(): Promise<void> {
    if (this.destroyed || this.authPaused) return;
    if (this.activeFlush) {
      this.flushAgain = true;
      return this.activeFlush;
    }

    const run = async () => {
      const execute = async () => {
        await this.flushUnlocked();
      };
      if (typeof navigator !== "undefined" && navigator.locks?.request) {
        await navigator.locks.request(
          `rust-home-server:outbox:${this.storage.userId}`,
          execute,
        );
      } else {
        await execute();
      }
    };

    this.activeFlush = run().finally(() => {
      this.activeFlush = null;
      if (
        this.flushAgain &&
        !this.destroyed &&
        !this.authPaused &&
        this.retryTimer === null
      ) {
        this.flushAgain = false;
        if (this.items.some((i) => i.status === "pending")) {
          void this.flush();
        }
      } else {
        this.flushAgain = false;
      }
    });
    return this.activeFlush;
  }

  private async flushUnlocked(): Promise<void> {
    if (this.destroyed || this.authPaused) return;
    this.clearRetryTimer();
    await this.reloadFromStorage(false);
    if (this.destroyed || this.authPaused) return;

    const hasRunnable = this.items.some((i) => i.status === "pending");
    if (!hasRunnable) return;

    this.syncing = true;
    this.emit();

    const blockedLanes = new Set<string>();
    const now = Date.now();
    for (const item of this.items) {
      const activeSyncInAnotherTab =
        item.status === "syncing" &&
        item.syncLeaseUntil !== undefined &&
        item.syncLeaseUntil > now;
      if (
        item.status === "conflict" ||
        item.status === "failed" ||
        activeSyncInAnotherTab
      ) {
        blockedLanes.add(item.lane);
      }
    }

    const fetchFn =
      this.callbacks.fetchImpl ??
      ((input: RequestInfo | URL, init?: RequestInit) => globalThis.fetch(input, init));
    const origin = typeof window !== "undefined" ? window.location.origin : "";

    try {
      const orderedIds = this.items.map((i) => i.id);

      for (const id of orderedIds) {
        if (this.destroyed || this.authPaused) break;
        const current = this.items.find((i) => i.id === id);
        if (!current || current.status !== "pending") continue;
        if (blockedLanes.has(current.lane)) continue;

        const syncingItem: OutboxItem = {
          ...current,
          status: "syncing",
          syncLeaseUntil: Date.now() + SYNC_LEASE_MS,
          updatedAt: Date.now(),
        };
        this.items = this.items.map((i) => (i.id === id ? syncingItem : i));
        await this.storage.putOutbox(syncingItem);
        if (this.destroyed) break;
        this.emit();

        const controller = new AbortController();
        this.abortController = controller;

        let response: Response;
        try {
          const headers: Record<string, string> = {
            "Idempotency-Key": syncingItem.idempotencyKey,
            "X-Expected-User-Id": this.storage.userId,
          };
          let bodyPayload: string | undefined;
          if (syncingItem.body !== undefined) {
            headers["Content-Type"] = "application/json";
            bodyPayload = JSON.stringify(syncingItem.body);
          }
          const url = syncingItem.path.startsWith("http")
            ? syncingItem.path
            : `${origin}${syncingItem.path}`;
          response = await fetchFn(url, {
            method: syncingItem.method,
            headers,
            body: bodyPayload,
            credentials: "same-origin",
            redirect: "manual",
            signal: controller.signal,
          });
        } catch {
          if (this.destroyed) break;
          const pendingAgain: OutboxItem = {
            ...syncingItem,
            status: "pending",
            syncLeaseUntil: undefined,
            attempts: syncingItem.attempts + 1,
            updatedAt: Date.now(),
          };
          this.items = this.items.map((i) => (i.id === id ? pendingAgain : i));
          await this.storage.putOutbox(pendingAgain);
          if (this.destroyed) break;
          this.callbacks.onNetworkOffline?.();
          this.scheduleRetry(computeBackoffMs(pendingAgain.attempts, null));
          break;
        } finally {
          if (this.abortController === controller) {
            this.abortController = null;
          }
        }

        if (this.destroyed) break;

        if (isCloudflareAccessRedirect(response)) {
          const pausedItem: OutboxItem = {
            ...syncingItem,
            status: "pending",
            syncLeaseUntil: undefined,
            updatedAt: Date.now(),
          };
          this.items = this.items.map((i) => (i.id === id ? pausedItem : i));
          await this.storage.putOutbox(pausedItem);
          if (this.destroyed) break;
          this.authPaused = "cf_access";
          this.callbacks.onCloudflareAccessExpired?.();
          break;
        }

        if (response.status === 401) {
          const pausedItem: OutboxItem = {
            ...syncingItem,
            status: "pending",
            syncLeaseUntil: undefined,
            updatedAt: Date.now(),
          };
          this.items = this.items.map((i) => (i.id === id ? pausedItem : i));
          await this.storage.putOutbox(pausedItem);
          if (this.destroyed) break;
          this.authPaused = "unauthorized";
          this.callbacks.onUnauthorized?.();
          break;
        }

        if (response.ok) {
          this.callbacks.onNetworkOnline?.();
          await this.storage.deleteOutbox(id);
          if (this.destroyed) break;
          this.items = this.items.filter((i) => i.id !== id);
          this.lastSyncedAt = Date.now();
          this.emit();
          this.broadcast();
          this.callbacks.onItemSynced?.(cloneSerializable(syncingItem), response);
          continue;
        }

        if (
          response.status >= 500 ||
          response.status === 408 ||
          response.status === 425 ||
          response.status === 429
        ) {
          const retryItem: OutboxItem = {
            ...syncingItem,
            status: "pending",
            syncLeaseUntil: undefined,
            attempts: syncingItem.attempts + 1,
            updatedAt: Date.now(),
          };
          this.items = this.items.map((i) => (i.id === id ? retryItem : i));
          await this.storage.putOutbox(retryItem);
          if (this.destroyed) break;
          this.scheduleRetry(
            computeBackoffMs(retryItem.attempts, response.headers.get("retry-after")),
          );
          break;
        }

        // Permanent 4xx (including 409 Conflict): block only this resource lane.
        this.callbacks.onNetworkOnline?.();
        const errMessage = await readErrorMessage(response);
        if (this.destroyed) break;
        const failedItem: OutboxItem = {
          ...syncingItem,
          status: response.status === 409 ? "conflict" : "failed",
          syncLeaseUntil: undefined,
          httpStatus: response.status,
          error: errMessage,
          updatedAt: Date.now(),
        };
        this.items = this.items.map((i) => (i.id === id ? failedItem : i));
        await this.storage.putOutbox(failedItem);
        if (this.destroyed) break;
        blockedLanes.add(failedItem.lane);
        this.emit();
        this.broadcast();
      }
    } finally {
      this.syncing = false;
      if (!this.destroyed) {
        this.emit();
      }
    }
  }

  destroy(): void {
    this.destroyed = true;
    this.flushAgain = false;
    this.abortController?.abort();
    this.abortController = null;
    this.clearRetryTimer();
    this.channel?.close();
    this.channel = null;
  }
}
