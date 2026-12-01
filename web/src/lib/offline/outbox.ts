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
  canSend?: () => boolean;
  onSnapshot?: (snapshot: OutboxSnapshot) => void;
  onItemSynced?: (item: OutboxItem, response: Response) => void;
  onItemDiscarded?: (item: OutboxItem) => void;
  onUnauthorized?: () => void;
  onUserMismatch?: () => void;
  onCloudflareAccessExpired?: () => void;
  onNetworkOffline?: () => void;
  onNetworkOnline?: () => void;
  fetchImpl?: (input: RequestInfo | URL, init?: RequestInit) => Promise<Response>;
}

const MAX_BACKOFF_MS = 60_000;
const MAX_RETRY_AFTER_MS = 600_000;
const BASE_BACKOFF_MS = 1_000;
const SYNC_LEASE_MS = 15_000;
const FETCH_TIMEOUT_MS = 30_000;
const MAX_RETRY_ATTEMPTS = 8;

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

  private isSendAllowed(): boolean {
    return !this.destroyed && !this.authPaused && (this.callbacks.canSend?.() ?? true);
  }

  private async withOutboxLock<T>(fn: () => Promise<T>): Promise<T> {
    if (typeof navigator !== "undefined" && navigator.locks?.request) {
      return navigator.locks.request(
        `rust-home-server:outbox:${this.storage.userId}`,
        fn,
      );
    }
    return fn();
  }

  private scheduleRetry(delayMs: number) {
    this.clearRetryTimer();
    if (this.destroyed) return;
    this.retryTimer = setTimeout(() => {
      this.retryTimer = null;
      if (this.isSendAllowed()) {
        void this.flush();
      }
    }, delayMs);
  }

  async init(): Promise<OutboxSnapshot> {
    await this.reloadFromStorage();
    return this.getSnapshot();
  }

  async reloadFromStorage(): Promise<void> {
    const loaded = await this.storage.listOutbox();
    if (this.destroyed) return;
    const now = Date.now();
    const updatedList: OutboxItem[] = [];
    for (const item of loaded) {
      const leaseExpired =
        item.syncLeaseUntil === undefined || item.syncLeaseUntil <= now;
      if (item.status === "syncing" && leaseExpired) {
        const recovered = await this.storage.updateOutboxIf(
          item.id,
          (cur) =>
            cur.status === "syncing" &&
            (cur.syncLeaseUntil === undefined || cur.syncLeaseUntil <= now),
          (cur) => ({
            ...cur,
            status: "pending",
            syncLeaseUntil: undefined,
            updatedAt: now,
          }),
        );
        if (this.destroyed) return;
        updatedList.push(recovered ?? item);
      } else {
        updatedList.push(item);
      }
    }
    this.items = updatedList;
    this.emit();
  }

  resumeAfterAuth(flushNow = true): void {
    if (this.authPaused !== null) {
      this.authPaused = null;
      this.emit();
      if (flushNow && this.isSendAllowed()) {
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
    if (this.isSendAllowed()) {
      void this.flush();
    }
    return item;
  }

  async retryItem(id: string): Promise<void> {
    if (this.destroyed) return;
    const updated = await this.withOutboxLock(() =>
      this.storage.updateOutboxIf(
        id,
        (cur) => cur.status === "conflict" || cur.status === "failed",
        (cur) => ({
          ...cur,
          // Mint a fresh idempotency key only after atomically verifying the item is
          // still conflicted/failed so a stale tab cannot resurrect completed work.
          idempotencyKey: generateIdempotencyKey(),
          status: "pending",
          error: undefined,
          httpStatus: undefined,
          syncLeaseUntil: undefined,
          attempts: 0,
          updatedAt: Date.now(),
        }),
      ),
    );
    if (this.destroyed) return;
    await this.reloadFromStorage();
    if (!updated) return;
    this.broadcast();
    if (this.isSendAllowed()) {
      await this.flush();
    }
  }

  async discardItem(id: string): Promise<void> {
    if (this.destroyed) return;
    const existing = this.items.find((i) => i.id === id);
    if (!existing) return;
    await this.withOutboxLock(() => this.storage.deleteOutbox(id));
    if (this.destroyed) return;
    this.bumpMutationSeq();
    this.items = this.items.filter((i) => i.id !== id);
    this.emit();
    this.broadcast();
    this.callbacks.onItemDiscarded?.(cloneSerializable(existing));
    if (this.items.some((i) => i.status === "pending") && this.isSendAllowed()) {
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
    if (!this.isSendAllowed()) return;
    if (this.activeFlush) {
      this.flushAgain = true;
      return this.activeFlush;
    }

    const run = async () => {
      await this.withOutboxLock(() => this.flushUnlocked());
    };

    this.activeFlush = run().finally(() => {
      this.activeFlush = null;
      if (this.flushAgain && this.isSendAllowed() && this.retryTimer === null) {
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
    if (!this.isSendAllowed()) return;
    this.clearRetryTimer();
    await this.reloadFromStorage();
    if (!this.isSendAllowed()) return;

    const now = Date.now();
    const blockedLanes = new Set<string>();
    let earliestLeaseExpiry: number | null = null;
    for (const item of this.items) {
      const activeSyncInAnotherTab =
        item.status === "syncing" &&
        item.syncLeaseUntil !== undefined &&
        item.syncLeaseUntil > now;
      if (activeSyncInAnotherTab && item.syncLeaseUntil !== undefined) {
        earliestLeaseExpiry =
          earliestLeaseExpiry === null
            ? item.syncLeaseUntil
            : Math.min(earliestLeaseExpiry, item.syncLeaseUntil);
      }
      if (
        item.status === "conflict" ||
        item.status === "failed" ||
        activeSyncInAnotherTab
      ) {
        blockedLanes.add(item.lane);
      }
    }

    const hasRunnable = this.items.some(
      (i) => i.status === "pending" && !blockedLanes.has(i.lane),
    );
    if (!hasRunnable) {
      if (earliestLeaseExpiry !== null) {
        this.scheduleRetry(Math.max(100, earliestLeaseExpiry - Date.now() + 50));
      }
      return;
    }

    this.syncing = true;
    this.emit();

    const fetchFn =
      this.callbacks.fetchImpl ??
      ((input: RequestInfo | URL, init?: RequestInit) => globalThis.fetch(input, init));
    const origin = typeof window !== "undefined" ? window.location.origin : "";
    let nextRetryDelayMs: number | null = null;

    try {
      const orderedIds = this.items.map((i) => i.id);

      for (const id of orderedIds) {
        if (!this.isSendAllowed()) break;
        const current = this.items.find((i) => i.id === id);
        if (!current || current.status !== "pending") continue;
        if (blockedLanes.has(current.lane)) continue;

        const leaseUntil = Date.now() + SYNC_LEASE_MS;
        const claimed = await this.storage.updateOutboxIf(
          id,
          (cur) => cur.status === "pending",
          (cur) => ({
            ...cur,
            status: "syncing",
            syncLeaseUntil: leaseUntil,
            updatedAt: Date.now(),
          }),
        );
        if (this.destroyed) break;
        if (!claimed) continue;

        this.items = this.items.map((i) => (i.id === id ? claimed : i));
        this.emit();

        const controller = new AbortController();
        this.abortController = controller;
        const timeoutId = setTimeout(() => controller.abort(), FETCH_TIMEOUT_MS);

        let response: Response;
        try {
          const headers: Record<string, string> = {
            "Idempotency-Key": claimed.idempotencyKey,
            "X-Expected-User-Id": this.storage.userId,
          };
          let bodyPayload: string | undefined;
          if (claimed.body !== undefined) {
            headers["Content-Type"] = "application/json";
            bodyPayload = JSON.stringify(claimed.body);
          }
          const url = claimed.path.startsWith("http")
            ? claimed.path
            : `${origin}${claimed.path}`;
          response = await fetchFn(url, {
            method: claimed.method,
            headers,
            body: bodyPayload,
            credentials: "same-origin",
            redirect: "manual",
            signal: controller.signal,
          });
        } catch {
          if (this.destroyed) break;
          const nextAttempts = claimed.attempts + 1;
          const pendingAgain = await this.storage.updateOutboxIf(
            id,
            (cur) => cur.status === "syncing",
            (cur) => ({
              ...cur,
              status: "pending",
              syncLeaseUntil: undefined,
              attempts: nextAttempts,
              updatedAt: Date.now(),
            }),
          );
          if (this.destroyed) break;
          if (pendingAgain) {
            this.items = this.items.map((i) => (i.id === id ? pendingAgain : i));
          }
          this.callbacks.onNetworkOffline?.();
          nextRetryDelayMs = computeBackoffMs(nextAttempts, null);
          break;
        } finally {
          clearTimeout(timeoutId);
          if (this.abortController === controller) {
            this.abortController = null;
          }
        }

        if (this.destroyed) break;

        if (isCloudflareAccessRedirect(response)) {
          const pausedItem = await this.storage.updateOutboxIf(
            id,
            (cur) => cur.status === "syncing",
            (cur) => ({
              ...cur,
              status: "pending",
              syncLeaseUntil: undefined,
              updatedAt: Date.now(),
            }),
          );
          if (this.destroyed) break;
          if (pausedItem) {
            this.items = this.items.map((i) => (i.id === id ? pausedItem : i));
          }
          this.authPaused = "cf_access";
          this.callbacks.onCloudflareAccessExpired?.();
          break;
        }

        if (response.headers.get("x-user-mismatch") === "1") {
          const pausedItem = await this.storage.updateOutboxIf(
            id,
            (cur) => cur.status === "syncing",
            (cur) => ({
              ...cur,
              status: "pending",
              syncLeaseUntil: undefined,
              updatedAt: Date.now(),
            }),
          );
          if (this.destroyed) break;
          if (pausedItem) {
            this.items = this.items.map((i) => (i.id === id ? pausedItem : i));
          }
          this.authPaused = "unauthorized";
          this.callbacks.onUserMismatch?.();
          break;
        }

        if (response.status === 401) {
          const pausedItem = await this.storage.updateOutboxIf(
            id,
            (cur) => cur.status === "syncing",
            (cur) => ({
              ...cur,
              status: "pending",
              syncLeaseUntil: undefined,
              updatedAt: Date.now(),
            }),
          );
          if (this.destroyed) break;
          if (pausedItem) {
            this.items = this.items.map((i) => (i.id === id ? pausedItem : i));
          }
          this.authPaused = "unauthorized";
          this.callbacks.onUnauthorized?.();
          break;
        }

        if (response.ok) {
          this.callbacks.onNetworkOnline?.();
          this.bumpMutationSeq();
          await this.storage.deleteOutbox(id);
          if (this.destroyed) break;
          this.items = this.items.filter((i) => i.id !== id);
          this.lastSyncedAt = Date.now();
          this.emit();
          this.broadcast();
          this.callbacks.onItemSynced?.(cloneSerializable(claimed), response);
          continue;
        }

        if (
          response.status >= 500 ||
          response.status === 408 ||
          response.status === 425 ||
          response.status === 429
        ) {
          const nextAttempts = claimed.attempts + 1;
          const errMessage = await readErrorMessage(response);
          if (this.destroyed) break;
          if (nextAttempts >= MAX_RETRY_ATTEMPTS) {
            const exhausted = await this.storage.updateOutboxIf(
              id,
              (cur) => cur.status === "syncing",
              (cur) => ({
                ...cur,
                status: "failed",
                syncLeaseUntil: undefined,
                attempts: nextAttempts,
                httpStatus: response.status,
                error: errMessage,
                updatedAt: Date.now(),
              }),
            );
            if (this.destroyed) break;
            if (exhausted) {
              this.items = this.items.map((i) => (i.id === id ? exhausted : i));
            }
            blockedLanes.add(claimed.lane);
            this.emit();
            this.broadcast();
            continue;
          }

          const retryItem = await this.storage.updateOutboxIf(
            id,
            (cur) => cur.status === "syncing",
            (cur) => ({
              ...cur,
              status: "pending",
              syncLeaseUntil: undefined,
              attempts: nextAttempts,
              updatedAt: Date.now(),
            }),
          );
          if (this.destroyed) break;
          if (retryItem) {
            this.items = this.items.map((i) => (i.id === id ? retryItem : i));
          }
          const delay = computeBackoffMs(nextAttempts, response.headers.get("retry-after"));
          nextRetryDelayMs =
            nextRetryDelayMs === null ? delay : Math.min(nextRetryDelayMs, delay);
          if (response.status === 429) {
            // Respect server-wide rate limiting by pausing remaining lanes.
            break;
          }
          // Isolate 5xx/408/425 to this lane so one broken payload cannot stall other lanes.
          blockedLanes.add(claimed.lane);
          this.emit();
          continue;
        }

        // Permanent 4xx (including 409 Conflict): block only this resource lane.
        this.callbacks.onNetworkOnline?.();
        const errMessage = await readErrorMessage(response);
        if (this.destroyed) break;
        const failedItem = await this.storage.updateOutboxIf(
          id,
          (cur) => cur.status === "syncing",
          (cur) => ({
            ...cur,
            status: response.status === 409 ? "conflict" : "failed",
            syncLeaseUntil: undefined,
            httpStatus: response.status,
            error: errMessage,
            updatedAt: Date.now(),
          }),
        );
        if (this.destroyed) break;
        if (failedItem) {
          this.items = this.items.map((i) => (i.id === id ? failedItem : i));
        }
        blockedLanes.add(claimed.lane);
        this.emit();
        this.broadcast();
      }
    } finally {
      this.syncing = false;
      if (!this.destroyed) {
        if (nextRetryDelayMs !== null) {
          this.scheduleRetry(nextRetryDelayMs);
        } else if (earliestLeaseExpiry !== null) {
          this.scheduleRetry(Math.max(100, earliestLeaseExpiry - Date.now() + 50));
        }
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
