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
  onReconcileUncached?: (item: OutboxItem, response: Response) => Promise<void>;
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
const SYNC_LEASE_MS = 45_000;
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

async function bufferResponse(response: Response, signal: AbortSignal): Promise<Response> {
  if (signal.aborted) {
    throw new DOMException("Aborted", "AbortError");
  }
  if (response.status === 204 || response.status === 205 || response.status === 304) {
    return new Response(null, {
      status: response.status,
      statusText: response.statusText,
      headers: response.headers,
    });
  }
  let onAbort: (() => void) | undefined;
  try {
    const bufPromise = response.arrayBuffer();
    bufPromise.catch(() => {});
    const buf = await Promise.race([
      bufPromise,
      new Promise<never>((_, reject) => {
        onAbort = () => reject(new DOMException("Aborted", "AbortError"));
        signal.addEventListener("abort", onAbort, { once: true });
      }),
    ]);
    return new Response(buf, {
      status: response.status,
      statusText: response.statusText,
      headers: response.headers,
    });
  } finally {
    if (onAbort) {
      signal.removeEventListener("abort", onAbort);
    }
  }
}

async function readErrorMessage(response: Response, signal: AbortSignal): Promise<string> {
  if (signal.aborted) {
    throw new DOMException("Aborted", "AbortError");
  }
  const contentType = response.headers.get("content-type") ?? "";
  if (!contentType.includes("application/json")) {
    return response.statusText || `HTTP ${response.status}`;
  }
  let onAbort: (() => void) | undefined;
  try {
    const jsonPromise = response.clone().json();
    // Prevent unhandled rejection if abort wins the race before json() rejects.
    jsonPromise.catch(() => {});
    const parsed = (await Promise.race([
      jsonPromise,
      new Promise<never>((_, reject) => {
        onAbort = () => reject(new DOMException("Aborted", "AbortError"));
        signal.addEventListener("abort", onAbort, { once: true });
      }),
    ])) as { error?: unknown };
    if (typeof parsed?.error === "string" && parsed.error.trim()) {
      return parsed.error.trim();
    }
  } catch (err) {
    if (signal.aborted) {
      throw err;
    }
    // Fall back to status text below.
  } finally {
    if (onAbort) {
      signal.removeEventListener("abort", onAbort);
    }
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
            this.bumpMutationSeq();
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
        (cur) =>
          !cur.indeterminate && (cur.status === "conflict" || cur.status === "failed"),
        (cur) => {
          // Only mint a fresh idempotency key after a confirmed permanent 4xx rejection;
          // retryable failures (5xx/408/425/429) may still be running or committed.
          const isPermanentClientError =
            cur.httpStatus !== undefined &&
            cur.httpStatus >= 400 &&
            cur.httpStatus < 500 &&
            cur.httpStatus !== 408 &&
            cur.httpStatus !== 425 &&
            cur.httpStatus !== 429;
          return {
            ...cur,
            idempotencyKey: isPermanentClientError
              ? generateIdempotencyKey()
              : cur.idempotencyKey,
            status: "pending",
            error: undefined,
            httpStatus: undefined,
            indeterminate: undefined,
            syncLeaseUntil: undefined,
            nextRetryAt: undefined,
            attempts: 0,
            updatedAt: Date.now(),
          };
        },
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
    if (existing.status === "syncing") {
      await this.reloadFromStorage();
      return;
    }
    const deleted = await this.withOutboxLock(() =>
      this.storage.deleteOutboxIf(
        id,
        (cur) =>
          cur.status !== "syncing" &&
          cur.status === existing.status &&
          cur.idempotencyKey === existing.idempotencyKey,
      ),
    );
    if (this.destroyed) return;
    if (!deleted) {
      await this.reloadFromStorage();
      return;
    }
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
      if (this.flushAgain && this.isSendAllowed()) {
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
    let earliestWakeAt: number | null = null;
    const noteWakeAt = (ts: number) => {
      earliestWakeAt = earliestWakeAt === null ? ts : Math.min(earliestWakeAt, ts);
    };

    for (const item of this.items) {
      const activeSyncInAnotherTab =
        item.status === "syncing" &&
        item.syncLeaseUntil !== undefined &&
        item.syncLeaseUntil > now;
      if (activeSyncInAnotherTab && item.syncLeaseUntil !== undefined) {
        noteWakeAt(item.syncLeaseUntil + 50);
      }
      const inBackoffCooldown =
        item.status === "pending" &&
        item.nextRetryAt !== undefined &&
        item.nextRetryAt > now;
      if (inBackoffCooldown && item.nextRetryAt !== undefined) {
        noteWakeAt(item.nextRetryAt);
      }
      if (
        item.status === "conflict" ||
        item.status === "failed" ||
        activeSyncInAnotherTab ||
        inBackoffCooldown
      ) {
        blockedLanes.add(item.lane);
      }
    }

    const hasRunnable = this.items.some(
      (i) => i.status === "pending" && !blockedLanes.has(i.lane),
    );
    if (!hasRunnable) {
      if (earliestWakeAt !== null) {
        this.scheduleRetry(Math.max(50, earliestWakeAt - Date.now()));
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
    const noteRetryDelay = (delayMs: number) => {
      nextRetryDelayMs =
        nextRetryDelayMs === null ? delayMs : Math.min(nextRetryDelayMs, delayMs);
    };

    const deferRetry = async (
      claimedItem: OutboxItem,
      markOffline = true,
    ): Promise<void> => {
      const nextAttempts = claimedItem.attempts + 1;
      const delay = computeBackoffMs(nextAttempts, null);
      const pendingAgain = await this.storage.updateOutboxIf(
        claimedItem.id,
        (cur) => cur.status === "syncing",
        (cur) => ({
          ...cur,
          status: "pending",
          syncLeaseUntil: undefined,
          nextRetryAt: Date.now() + delay,
          attempts: nextAttempts,
          updatedAt: Date.now(),
        }),
      );
      if (this.destroyed) return;
      if (pendingAgain) {
        this.items = this.items.map((i) => (i.id === claimedItem.id ? pendingAgain : i));
      }
      if (markOffline) {
        this.callbacks.onNetworkOffline?.();
      }
      noteRetryDelay(delay);
    };

    try {
      const orderedIds = this.items.map((i) => i.id);

      for (const id of orderedIds) {
        if (!this.isSendAllowed()) break;
        const current = this.items.find((i) => i.id === id);
        if (!current || current.status !== "pending") continue;
        if (blockedLanes.has(current.lane)) continue;

        const claimNow = Date.now();
        const leaseUntil = claimNow + SYNC_LEASE_MS;
        let persistedRetryAt: number | undefined;
        const claimed = await this.storage.updateOutboxIf(
          id,
          (cur) => {
            if (cur.status !== "pending") return false;
            if (cur.nextRetryAt !== undefined && cur.nextRetryAt > claimNow) {
              persistedRetryAt = cur.nextRetryAt;
              return false;
            }
            return true;
          },
          (cur) => ({
            ...cur,
            status: "syncing",
            syncLeaseUntil: leaseUntil,
            nextRetryAt: undefined,
            updatedAt: claimNow,
          }),
        );
        if (this.destroyed) break;
        if (!claimed) {
          // Another tab claimed or backed off the lane head; block this lane to preserve FIFO.
          blockedLanes.add(current.lane);
          noteRetryDelay(
            persistedRetryAt !== undefined
              ? Math.max(50, persistedRetryAt - Date.now())
              : 1000,
          );
          continue;
        }

        this.items = this.items.map((i) => (i.id === id ? claimed : i));
        this.emit();

        const controller = new AbortController();
        this.abortController = controller;
        const timeoutId = setTimeout(() => controller.abort(), FETCH_TIMEOUT_MS);

        try {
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
            await deferRetry(claimed);
            break;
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
            const committedUncached =
              response.headers.get("idempotency-committed-uncached") === "true";

            if (committedUncached) {
              clearTimeout(timeoutId);
              this.callbacks.onNetworkOnline?.();
              if (this.callbacks.onReconcileUncached) {
                try {
                  await this.callbacks.onReconcileUncached(
                    cloneSerializable(claimed),
                    response,
                  );
                } catch {
                  if (this.destroyed) break;
                  await deferRetry(claimed, false);
                  if (this.destroyed) break;
                  blockedLanes.add(claimed.lane);
                  this.emit();
                  continue;
                }
                if (this.destroyed) break;
                this.bumpMutationSeq();
                await this.storage.deleteOutbox(id);
                if (this.destroyed) break;
                this.items = this.items.filter((i) => i.id !== id);
                this.lastSyncedAt = Date.now();
                this.emit();
                this.broadcast();
                continue;
              }

              this.bumpMutationSeq();
              await this.storage.clearCache();
              if (this.destroyed) break;
              const uncachedItem = await this.storage.updateOutboxIf(
                id,
                (cur) => cur.status === "syncing",
                (cur) => ({
                  ...cur,
                  status: "failed",
                  syncLeaseUntil: undefined,
                  nextRetryAt: undefined,
                  httpStatus: response.status,
                  error:
                    "Change was saved on the server, but its response could not be replayed. Refresh to verify, then discard.",
                  updatedAt: Date.now(),
                }),
              );
              if (this.destroyed) break;
              if (uncachedItem) {
                this.items = this.items.map((i) => (i.id === id ? uncachedItem : i));
              }
              blockedLanes.add(claimed.lane);
              this.emit();
              this.broadcast();
              continue;
            }

            let bufferedResponse: Response;
            try {
              bufferedResponse = await bufferResponse(response, controller.signal);
            } catch {
              void response.body?.cancel().catch(() => {});
              if (this.destroyed) break;
              await deferRetry(claimed);
              break;
            }
            clearTimeout(timeoutId);
            if (this.destroyed) break;
            this.callbacks.onNetworkOnline?.();
            this.bumpMutationSeq();
            await this.storage.deleteOutbox(id);
            if (this.destroyed) break;
            this.items = this.items.filter((i) => i.id !== id);
            this.lastSyncedAt = Date.now();
            this.emit();
            this.broadcast();
            this.callbacks.onItemSynced?.(cloneSerializable(claimed), bufferedResponse);
            continue;
          }

          if (
            response.status >= 500 ||
            response.status === 408 ||
            response.status === 425 ||
            response.status === 429
          ) {
            const nextAttempts = claimed.attempts + 1;
            let errMessage: string;
            try {
              errMessage = await readErrorMessage(response, controller.signal);
            } catch {
              void response.body?.cancel().catch(() => {});
              if (this.destroyed) break;
              await deferRetry(claimed);
              break;
            }
            if (this.destroyed) break;
            if (nextAttempts >= MAX_RETRY_ATTEMPTS) {
              const exhausted = await this.storage.updateOutboxIf(
                id,
                (cur) => cur.status === "syncing",
                (cur) => ({
                  ...cur,
                  status: "failed",
                  syncLeaseUntil: undefined,
                  nextRetryAt: undefined,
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

            const delay = computeBackoffMs(nextAttempts, response.headers.get("retry-after"));
            const retryItem = await this.storage.updateOutboxIf(
              id,
              (cur) => cur.status === "syncing",
              (cur) => ({
                ...cur,
                status: "pending",
                syncLeaseUntil: undefined,
                nextRetryAt: Date.now() + delay,
                attempts: nextAttempts,
                updatedAt: Date.now(),
              }),
            );
            if (this.destroyed) break;
            if (retryItem) {
              this.items = this.items.map((i) => (i.id === id ? retryItem : i));
            }
            noteRetryDelay(delay);
            if (response.status === 429) {
              break;
            }
            blockedLanes.add(claimed.lane);
            this.emit();
            continue;
          }

          // Permanent 4xx (including 409 Conflict): block only this resource lane.
          let errMessage: string;
          try {
            errMessage = await readErrorMessage(response, controller.signal);
          } catch {
            void response.body?.cancel().catch(() => {});
            if (this.destroyed) break;
            await deferRetry(claimed);
            break;
          }
          if (this.destroyed) break;
          this.callbacks.onNetworkOnline?.();
          const isIndeterminate =
            response.headers.get("idempotency-outcome") === "indeterminate";
          if (isIndeterminate) {
            this.bumpMutationSeq();
            await this.storage.clearCache();
            if (this.destroyed) break;
          }
          const failedItem = await this.storage.updateOutboxIf(
            id,
            (cur) => cur.status === "syncing",
            (cur) => ({
              ...cur,
              status: response.status === 409 && !isIndeterminate ? "conflict" : "failed",
              syncLeaseUntil: undefined,
              nextRetryAt: undefined,
              httpStatus: response.status,
              indeterminate: isIndeterminate || undefined,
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
        } finally {
          clearTimeout(timeoutId);
          if (this.abortController === controller) {
            this.abortController = null;
          }
        }
      }
    } finally {
      this.syncing = false;
      if (!this.destroyed) {
        const wakeDelayMs =
          earliestWakeAt !== null ? Math.max(50, earliestWakeAt - Date.now()) : null;
        const scheduleDelayMs =
          nextRetryDelayMs !== null && wakeDelayMs !== null
            ? Math.min(nextRetryDelayMs, wakeDelayMs)
            : (nextRetryDelayMs ?? wakeDelayMs);
        if (scheduleDelayMs !== null) {
          this.scheduleRetry(scheduleDelayMs);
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
