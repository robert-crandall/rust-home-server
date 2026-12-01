import { describe, expect, it, vi } from "vitest";
import { api, isCloudflareAccessRedirect } from "../api/client";
import {
  buildCacheKey,
  deleteUserOfflineDatabase,
  generateIdempotencyKey,
  MemoryOfflineStorage,
  OfflineOutbox,
  OfflineReadCache,
  openOfflineStorage,
} from "./index";
import { injectNextCacheQuotaError } from "./test-idb";

function jsonResp(body: unknown, status = 200, headers?: Record<string, string>): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json", ...headers },
  });
}

describe("offline read cache & SWR", () => {
  it("normalizes query parameters deterministically in cache keys", () => {
    expect(buildCacheKey("/api/leaderboard", { repo: "foo", days: 90, empty: "" })).toBe(
      "/api/leaderboard?days=90&repo=foo",
    );
    expect(buildCacheKey("/api/leaderboard", { days: 90, repo: "foo", omit: undefined })).toBe(
      "/api/leaderboard?days=90&repo=foo",
    );
    expect(buildCacheKey("/api/today")).toBe("/api/today");
  });

  it("delivers cached data immediately, then updates with fresh data, and falls back offline", async () => {
    const storage = new MemoryOfflineStorage("user-1", false);
    const cache = new OfflineReadCache(storage);

    await cache.set("/api/today", { items: ["cached-task"] });

    const seen: Array<{ items: string[]; fromCache: boolean }> = [];
    const res = await cache.swr<{ items: string[] }>(
      "/api/today",
      async () => ({ data: { items: ["fresh-task"] } }),
      (data, meta) => seen.push({ items: data.items, fromCache: meta.fromCache }),
    );

    expect(seen).toEqual([
      { items: ["cached-task"], fromCache: true },
      { items: ["fresh-task"], fromCache: false },
    ]);
    expect(res.offline).toBe(false);
    expect(res.data).toEqual({ items: ["fresh-task"] });

    // Offline load preserves cached fresh value without throwing.
    const offlineSeen: string[][] = [];
    const offlineRes = await cache.swr<{ items: string[] }>(
      "/api/today",
      async () => {
        throw new TypeError("Failed to fetch");
      },
      (data) => offlineSeen.push(data.items),
    );
    expect(offlineSeen).toEqual([["fresh-task"]]);
    expect(offlineRes.offline).toBe(true);
    expect(offlineRes.fromCache).toBe(true);
    expect(offlineRes.data).toEqual({ items: ["fresh-task"] });
  });

  it("does not clobber optimistic state when a mutation occurs while a GET is in flight", async () => {
    const storage = new MemoryOfflineStorage("user-1", false);
    let mutSeq = 0;
    const cache = new OfflineReadCache(storage, () => mutSeq);

    let resolveFetch!: (val: { data: { count: number } }) => void;
    const inflight = new Promise<{ data: { count: number } }>((resolve) => {
      resolveFetch = resolve;
    });

    const delivered: number[] = [];
    const swrPromise = cache.swr<{ count: number }>(
      "/api/items",
      () => inflight,
      (data) => delivered.push(data.count),
    );

    // Local mutation occurs before the stale GET resolves.
    mutSeq += 1;
    resolveFetch({ data: { count: 1 } });
    await swrPromise;

    expect(delivered).toEqual([]);
  });

  it("isolates cached reads and outbox entries between users", async () => {
    const storageA = new MemoryOfflineStorage("user-a", false);
    const storageB = new MemoryOfflineStorage("user-b", false);
    const cacheA = new OfflineReadCache(storageA);
    const cacheB = new OfflineReadCache(storageB);

    await cacheA.set("/api/today", { owner: "alice" });
    expect((await cacheA.get("/api/today"))?.data).toEqual({ owner: "alice" });
    expect(await cacheB.get("/api/today")).toBeNull();
  });
});

describe("offline ordered lane outbox", () => {
  it("replays writes in FIFO order with Idempotency-Key headers", async () => {
    const storage = new MemoryOfflineStorage("user-1", false);
    const sent: Array<{ method: string; path: string; key: string | null; body: unknown }> = [];

    const outbox = new OfflineOutbox(storage, {
      fetchImpl: async (input, init) => {
        const url = new URL(String(input), "http://localhost");
        const headers = new Headers(init?.headers);
        sent.push({
          method: init?.method ?? "GET",
          path: url.pathname,
          key: headers.get("Idempotency-Key"),
          body: init?.body ? JSON.parse(String(init.body)) : undefined,
        });
        return jsonResp({ ok: true }, 200);
      },
    });
    await outbox.init();

    await outbox.enqueue({ method: "POST", path: "/api/tasks", body: { title: "One" }, label: "Create One" });
    await outbox.enqueue({ method: "PATCH", path: "/api/tasks/1", body: { done: true }, label: "Complete One" });
    await outbox.flush();

    expect(sent.map((r) => `${r.method} ${r.path}`)).toEqual([
      "POST /api/tasks",
      "PATCH /api/tasks/1",
    ]);
    expect(sent[0].key).toBeTruthy();
    expect(sent[1].key).toBeTruthy();
    expect(sent[0].key).not.toBe(sent[1].key);
    expect(outbox.getSnapshot().items).toEqual([]);
    outbox.destroy();
  });

  it("blocks only the conflicted lane on 409 while unrelated lanes flush, and mints a fresh key on retry", async () => {
    const storage = new MemoryOfflineStorage("user-1", false);
    const seenKeys: string[] = [];
    let shouldConflict = true;

    const outbox = new OfflineOutbox(storage, {
      fetchImpl: async (input, init) => {
        const url = new URL(String(input), "http://localhost");
        const headers = new Headers(init?.headers);
        if (url.pathname === "/api/tasks/a") {
          seenKeys.push(headers.get("Idempotency-Key") ?? "");
          if (shouldConflict) {
            return jsonResp({ error: "task changed elsewhere" }, 409);
          }
          return jsonResp({ ok: true }, 200);
        }
        return jsonResp({ ok: true }, 200);
      },
    });
    await outbox.init();

    const firstA = await outbox.enqueue({
      lane: "task:a",
      method: "PATCH",
      path: "/api/tasks/a",
      body: { title: "Edit A1" },
      label: "Edit A1",
    });
    await outbox.enqueue({
      lane: "task:a",
      method: "PATCH",
      path: "/api/tasks/a/step",
      body: { done: true },
      label: "Edit A2",
    });
    await outbox.enqueue({
      lane: "task:b",
      method: "PATCH",
      path: "/api/tasks/b",
      body: { title: "Edit B" },
      label: "Edit B",
    });

    await outbox.flush();

    // Lane B flushed cleanly; lane A item 1 is conflicted and item 2 stays pending behind it.
    const snap = outbox.getSnapshot();
    expect(snap.items).toHaveLength(2);
    expect(snap.items[0].id).toBe(firstA.id);
    expect(snap.items[0].status).toBe("conflict");
    expect(snap.items[0].error).toBe("task changed elsewhere");
    expect(snap.items[1].status).toBe("pending");
    expect(snap.attentionCount).toBe(1);
    expect(snap.pendingCount).toBe(1);

    // Retry mints a NEW idempotency key and flushes both lane A items.
    shouldConflict = false;
    await outbox.retryItem(firstA.id);
    expect(seenKeys).toHaveLength(2);
    expect(seenKeys[1]).not.toBe(seenKeys[0]);
    expect(outbox.getSnapshot().items).toEqual([]);
    outbox.destroy();
  });

  it("discards a failed item and unblocks subsequent items in that lane", async () => {
    const storage = new MemoryOfflineStorage("user-1", false);
    const paths: string[] = [];
    const onDiscarded = vi.fn();

    const outbox = new OfflineOutbox(storage, {
      onItemDiscarded: onDiscarded,
      fetchImpl: async (input) => {
        const url = new URL(String(input), "http://localhost");
        paths.push(url.pathname);
        if (url.pathname === "/api/bad") return jsonResp({ error: "invalid payload" }, 400);
        return jsonResp({ ok: true }, 200);
      },
    });
    await outbox.init();

    const bad = await outbox.enqueue({ lane: "l1", method: "POST", path: "/api/bad", label: "Bad" });
    await outbox.enqueue({ lane: "l1", method: "POST", path: "/api/good", label: "Good" });

    await outbox.flush();
    expect(paths).toEqual(["/api/bad"]);
    expect(outbox.getSnapshot().items[0].status).toBe("failed");

    await outbox.discardItem(bad.id);
    // Wait for triggered flush to finish.
    await outbox.flush();
    expect(onDiscarded).toHaveBeenCalledTimes(1);
    expect(paths).toEqual(["/api/bad", "/api/good"]);
    expect(outbox.getSnapshot().items).toEqual([]);
    outbox.destroy();
  });

  it("pauses without deleting queued mutations on 401 or Cloudflare Access redirect", async () => {
    const storage = new MemoryOfflineStorage("user-1", false);
    const onUnauth = vi.fn();
    const onCf = vi.fn();
    let mode: "401" | "cf" = "cf";

    const outbox = new OfflineOutbox(storage, {
      onUnauthorized: onUnauth,
      onCloudflareAccessExpired: onCf,
      fetchImpl: async () => {
        if (mode === "cf") {
          return { type: "opaqueredirect", status: 0, ok: false, headers: new Headers() } as Response;
        }
        return jsonResp({ error: "authentication required" }, 401);
      },
    });
    await outbox.init();

    await outbox.enqueue({ method: "POST", path: "/api/tasks", body: { title: "Keep me" }, label: "Create" });
    await outbox.flush();

    expect(onCf).toHaveBeenCalledTimes(1);
    expect(outbox.getSnapshot().authPaused).toBe("cf_access");
    expect(outbox.getSnapshot().items).toHaveLength(1);
    expect(outbox.getSnapshot().items[0].status).toBe("pending");

    mode = "401";
    outbox.resumeAfterAuth();
    await outbox.flush();
    expect(onUnauth).toHaveBeenCalledTimes(1);
    expect(outbox.getSnapshot().authPaused).toBe("unauthorized");
    expect(outbox.getSnapshot().items).toHaveLength(1);
    outbox.destroy();
  });

  it("keeps items pending on network error or 503 Retry-After and generates valid UUIDv4 keys", async () => {
    const key = generateIdempotencyKey();
    expect(key).toMatch(/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);

    const storage = new MemoryOfflineStorage("user-1", false);
    const onOffline = vi.fn();
    const outbox = new OfflineOutbox(storage, {
      onNetworkOffline: onOffline,
      fetchImpl: async () => {
        throw new TypeError("Failed to fetch");
      },
    });
    await outbox.init();

    await outbox.enqueue({ method: "POST", path: "/api/tasks", body: { title: "Offline" }, label: "Offline" });
    await outbox.flush();

    expect(onOffline).toHaveBeenCalledTimes(1);
    expect(outbox.getSnapshot().items).toHaveLength(1);
    expect(outbox.getSnapshot().items[0].status).toBe("pending");
    expect(outbox.getSnapshot().items[0].attempts).toBe(1);
    outbox.destroy();
  });

  it("flushes mutations enqueued while another flush is in flight and aborts on destroy", async () => {
    const storage = new MemoryOfflineStorage("user-1", false);
    const seenPaths: string[] = [];
    let releaseFirst!: () => void;

    const outbox = new OfflineOutbox(storage, {
      fetchImpl: async (input, init) => {
        const url = new URL(String(input), "http://localhost");
        seenPaths.push(url.pathname);
        if (url.pathname === "/api/first") {
          await new Promise<void>((resolve) => {
            releaseFirst = resolve;
          });
        }
        if (init?.signal?.aborted) throw new DOMException("Aborted", "AbortError");
        return jsonResp({ ok: true }, 200);
      },
    });
    await outbox.init();

    await outbox.enqueue({ method: "POST", path: "/api/first", label: "First" });
    const firstFlush = outbox.flush();
    // Wait until /api/first is in flight, then enqueue /api/second during the active flush.
    await new Promise((r) => setTimeout(r, 10));
    await outbox.enqueueAndFlush({ method: "POST", path: "/api/second", label: "Second" });
    releaseFirst();
    await firstFlush;
    await new Promise((r) => setTimeout(r, 10));

    expect(seenPaths).toEqual(["/api/first", "/api/second"]);
    expect(outbox.getSnapshot().items).toEqual([]);
    outbox.destroy();
  });

  it("aborts in-flight fetch on destroy without sending follow-up items or losing persisted work", async () => {
    const storage = new MemoryOfflineStorage("user-abort", false);
    const seenPaths: string[] = [];
    let observedSignal: AbortSignal | undefined;

    const outbox = new OfflineOutbox(storage, {
      fetchImpl: (input, init) => {
        const url = new URL(String(input), "http://localhost");
        seenPaths.push(url.pathname);
        observedSignal = init?.signal ?? undefined;
        return new Promise<Response>((_resolve, reject) => {
          init?.signal?.addEventListener("abort", () => {
            reject(new DOMException("Aborted", "AbortError"));
          });
        });
      },
    });
    await outbox.init();

    await outbox.enqueue({ method: "POST", path: "/api/one", label: "One" });
    await outbox.enqueue({ method: "POST", path: "/api/two", label: "Two" });
    const flushPromise = outbox.flush();
    await new Promise((r) => setTimeout(r, 10));

    outbox.destroy();
    await flushPromise;

    expect(observedSignal?.aborted).toBe(true);
    expect(seenPaths).toEqual(["/api/one"]);
    // Both items remain persisted for recovery in storage.
    expect(await storage.listOutbox()).toHaveLength(2);
  });

  it("honors Retry-After delays (numeric and HTTP-date) while preserving Idempotency-Key", async () => {
    vi.useFakeTimers();
    try {
      const storage = new MemoryOfflineStorage("user-retry-after", false);
      const seenKeys: string[] = [];
      let call = 0;

      const outbox = new OfflineOutbox(storage, {
        fetchImpl: async (_input, init) => {
          call += 1;
          seenKeys.push(new Headers(init?.headers).get("Idempotency-Key") ?? "");
          if (call === 1) {
            return jsonResp({ error: "slow down" }, 429, { "Retry-After": "2" });
          }
          if (call === 2) {
            const targetDate = new Date(Date.now() + 3000).toUTCString();
            return jsonResp({ error: "busy" }, 503, { "Retry-After": targetDate });
          }
          return jsonResp({ ok: true }, 200);
        },
      });
      await outbox.init();

      await outbox.enqueue({ method: "POST", path: "/api/tasks", label: "Rate limited" });
      await outbox.flush();
      expect(call).toBe(1);

      await vi.advanceTimersByTimeAsync(1900);
      expect(call).toBe(1);
      await vi.advanceTimersByTimeAsync(200);
      expect(call).toBe(2);

      await vi.advanceTimersByTimeAsync(3100);
      expect(call).toBe(3);
      expect(seenKeys[0]).toBe(seenKeys[1]);
      expect(seenKeys[1]).toBe(seenKeys[2]);
      expect(outbox.getSnapshot().items).toEqual([]);
      outbox.destroy();
    } finally {
      vi.useRealTimers();
    }
  });

  it("coordinates two tabs sharing storage so stale Retry cannot resurrect completed work", async () => {
    const storageA = new MemoryOfflineStorage("shared-user", false);
    const storageB = new MemoryOfflineStorage("shared-user", false);
    const calls: string[] = [];
    let shouldFail = true;

    const makeFetch = () => async (input: RequestInfo | URL) => {
      const url = new URL(String(input), "http://localhost");
      calls.push(url.pathname);
      if (shouldFail) return jsonResp({ error: "conflict" }, 409);
      return jsonResp({ ok: true }, 200);
    };

    const tabA = new OfflineOutbox(storageA, { fetchImpl: makeFetch() });
    const tabB = new OfflineOutbox(storageB, { fetchImpl: makeFetch() });
    await tabA.init();
    await tabB.init();

    const item = await tabA.enqueue({ lane: "task:1", method: "PATCH", path: "/api/tasks/1", label: "Edit" });
    await tabA.flush();
    await tabB.reloadFromStorage();
    expect(tabA.getSnapshot().items[0].status).toBe("conflict");
    expect(tabB.getSnapshot().items[0].status).toBe("conflict");

    // Tab A retries and succeeds (deleting the item from shared storage).
    shouldFail = false;
    await tabA.retryItem(item.id);
    expect(tabA.getSnapshot().items).toEqual([]);

    // Tab B clicks Retry on its stale snapshot -> transactional update sees item gone and does NOT resend.
    const callsBeforeStaleRetry = calls.length;
    await tabB.retryItem(item.id);
    expect(calls.length).toBe(callsBeforeStaleRetry);
    expect(tabB.getSnapshot().items).toEqual([]);

    tabA.destroy();
    tabB.destroy();
  });

  it("keeps fetch timeout and destroy() abort active while consuming stalled error bodies", async () => {
    vi.useFakeTimers();
    try {
      const storage = new MemoryOfflineStorage("user-stalled-body", false);
      const outbox = new OfflineOutbox(storage, {
        fetchImpl: async () =>
          ({
            ok: false,
            status: 500,
            statusText: "Internal Server Error",
            headers: new Headers({ "Content-Type": "application/json" }),
            body: { cancel: vi.fn(async () => {}) },
            clone() {
              return {
                json: () => new Promise(() => {}),
              };
            },
          }) as unknown as Response,
      });
      await outbox.init();
      await outbox.enqueue({ method: "POST", path: "/api/stall", label: "Stall" });

      const flushPromise = outbox.flush();
      await vi.advanceTimersByTimeAsync(30_000);
      await flushPromise;

      const snap = outbox.getSnapshot();
      expect(snap.syncing).toBe(false);
      expect(snap.items).toHaveLength(1);
      expect(snap.items[0].status).toBe("pending");
      expect(snap.items[0].attempts).toBe(1);
      expect(snap.items[0].nextRetryAt).toBeGreaterThan(Date.now());
      outbox.destroy();
    } finally {
      vi.useRealTimers();
    }
  });

  it("reconciles idempotency-committed-uncached responses before deleting and marks uncached without reconciler", async () => {
    const storage1 = new MemoryOfflineStorage("user-uncached-1", false);
    let reconcileAttempts = 0;
    const synced = vi.fn();
    const outbox1 = new OfflineOutbox(storage1, {
      onItemSynced: synced,
      onReconcileUncached: async () => {
        reconcileAttempts += 1;
        if (reconcileAttempts === 1) {
          throw new Error("reconcile fetch failed");
        }
      },
      fetchImpl: async () =>
        new Response(null, {
          status: 201,
          headers: {
            "idempotency-replayed": "true",
            "idempotency-committed-uncached": "true",
          },
        }),
    });
    await outbox1.init();
    const item = await outbox1.enqueue({ method: "POST", path: "/api/big", label: "Big" });
    await outbox1.flush();

    // First reconciliation failed -> item stays pending for retry; onItemSynced not called.
    expect(reconcileAttempts).toBe(1);
    expect(outbox1.getSnapshot().items).toHaveLength(1);
    expect(outbox1.getSnapshot().items[0].status).toBe("pending");
    expect(synced).not.toHaveBeenCalled();

    // Clear cooldown to simulate retry; second reconciliation succeeds and deletes item.
    await storage1.updateOutboxIf(
      item.id,
      () => true,
      (cur) => ({ ...cur, nextRetryAt: undefined }),
    );
    await outbox1.flush();
    expect(reconcileAttempts).toBe(2);
    expect(outbox1.getSnapshot().items).toEqual([]);
    expect(synced).not.toHaveBeenCalled();
    outbox1.destroy();

    // Without a reconciler, clear cache and mark failed instead of silently deleting.
    const storage2 = new MemoryOfflineStorage("user-uncached-2", false);
    await storage2.putCache({ key: "/api/big", data: { stale: true }, cachedAt: Date.now() });
    const outbox2 = new OfflineOutbox(storage2, {
      onItemSynced: synced,
      fetchImpl: async () =>
        new Response(null, {
          status: 200,
          headers: {
            "idempotency-replayed": "true",
            "idempotency-committed-uncached": "true",
          },
        }),
    });
    await outbox2.init();
    await outbox2.enqueue({ method: "POST", path: "/api/big", label: "Big no reconciler" });
    await outbox2.flush();
    expect(outbox2.getSnapshot().items).toHaveLength(1);
    expect(outbox2.getSnapshot().items[0].status).toBe("failed");
    expect(await storage2.getCache("/api/big")).toBeNull();
    expect(synced).not.toHaveBeenCalled();
    outbox2.destroy();
  });

  it("advances mutation fence on cross-tab BroadcastChannel outbox change", async () => {
    const channels = new Map<string, Set<{ onmessage: ((ev: MessageEvent) => void) | null }>>();
    const OriginalBC = globalThis.BroadcastChannel;
    class FakeBroadcastChannel {
      name: string;
      onmessage: ((ev: MessageEvent) => void) | null = null;
      constructor(name: string) {
        this.name = name;
        let set = channels.get(name);
        if (!set) {
          set = new Set();
          channels.set(name, set);
        }
        set.add(this);
      }
      postMessage(data: unknown) {
        for (const peer of channels.get(this.name) ?? []) {
          if (peer !== this) peer.onmessage?.({ data } as MessageEvent);
        }
      }
      close() {
        channels.get(this.name)?.delete(this);
      }
    }

    Object.defineProperty(globalThis, "BroadcastChannel", {
      configurable: true,
      writable: true,
      value: FakeBroadcastChannel,
    });
    try {
      const storageA = new MemoryOfflineStorage("user-xtab-fence", false);
      const storageB = new MemoryOfflineStorage("user-xtab-fence", false);
      const tabA = new OfflineOutbox(storageA);
      const tabB = new OfflineOutbox(storageB, {
        fetchImpl: async () => jsonResp({ ok: true }, 200),
      });
      const cacheA = new OfflineReadCache(storageA, () => tabA.getMutationSeq());

      let resolveGet!: (val: { data: { version: number } }) => void;
      const delivered: number[] = [];
      const swrPromise = cacheA.swr<{ version: number }>(
        "/api/items",
        () => new Promise((resolve) => (resolveGet = resolve)),
        (data) => delivered.push(data.version),
      );

      // Tab B completes a mutation while Tab A's GET is in flight.
      await tabB.enqueue({ method: "POST", path: "/api/items", label: "Cross-tab write" });
      await tabB.flush();

      resolveGet({ data: { version: 1 } });
      await swrPromise;

      expect(delivered).toEqual([]);
      expect(await storageA.getCache("/api/items")).toBeNull();
      tabA.destroy();
      tabB.destroy();
    } finally {
      Object.defineProperty(globalThis, "BroadcastChannel", {
        configurable: true,
        writable: true,
        value: OriginalBC,
      });
    }
  });

  it("flushes an independent lane enqueued while another lane enters Retry-After cooldown", async () => {
    const storage = new MemoryOfflineStorage("user-lane-followup", false);
    const seenPaths: string[] = [];
    let outbox!: OfflineOutbox;

    outbox = new OfflineOutbox(storage, {
      fetchImpl: async (input) => {
        const path = new URL(String(input), "http://localhost").pathname;
        seenPaths.push(path);
        if (path === "/api/lane-a") {
          // Enqueue independent lane B while lane A's failing request is in flight.
          void outbox.enqueueAndFlush({
            lane: "lane-b",
            method: "POST",
            path: "/api/lane-b",
            label: "Lane B",
          });
          return jsonResp({ error: "busy" }, 503, { "Retry-After": "300" });
        }
        return jsonResp({ ok: true }, 200);
      },
    });
    await outbox.init();
    await outbox.enqueue({ lane: "lane-a", method: "POST", path: "/api/lane-a", label: "Lane A" });
    await outbox.flush();
    // Wait a tick for the follow-up flush triggered in finally().
    await new Promise((r) => setTimeout(r, 20));

    expect(seenPaths).toEqual(["/api/lane-a", "/api/lane-b"]);
    expect(outbox.getSnapshot().items.map((i) => i.lane)).toEqual(["lane-a"]);
    outbox.destroy();
  });

  it("checks persisted nextRetryAt atomically when claiming items without Web Locks", async () => {
    const base = new MemoryOfflineStorage("user-claim-deadline", false);
    let injectedCooldown = false;
    const racingStorage: typeof base = {
      userId: base.userId,
      degraded: base.degraded,
      getCache: base.getCache.bind(base),
      putCache: base.putCache.bind(base),
      deleteCache: base.deleteCache.bind(base),
      clearCache: base.clearCache.bind(base),
      listOutbox: base.listOutbox.bind(base),
      appendOutbox: base.appendOutbox.bind(base),
      putOutbox: base.putOutbox.bind(base),
      deleteOutbox: base.deleteOutbox.bind(base),
      deleteOutboxIf: base.deleteOutboxIf.bind(base),
      clearOutbox: base.clearOutbox.bind(base),
      close: base.close.bind(base),
      async updateOutboxIf(id, predicate, updater) {
        // Simulate Tab A persisting a Retry-After deadline right before Tab B's claim runs.
        if (!injectedCooldown) {
          injectedCooldown = true;
          await base.updateOutboxIf(
            id,
            () => true,
            (cur) => ({ ...cur, status: "pending", nextRetryAt: Date.now() + 60_000 }),
          );
        }
        return base.updateOutboxIf(id, predicate, updater);
      },
    };

    const fetchMock = vi.fn(async () => jsonResp({ ok: true }, 200));
    const outbox = new OfflineOutbox(racingStorage, { fetchImpl: fetchMock });
    await outbox.init();
    await outbox.enqueue({ method: "POST", path: "/api/rate-limited", label: "Rate limited" });
    await outbox.flush();

    expect(fetchMock).not.toHaveBeenCalled();
    const persisted = await base.listOutbox();
    expect(persisted).toHaveLength(1);
    expect(persisted[0].status).toBe("pending");
    expect(persisted[0].nextRetryAt).toBeGreaterThan(Date.now());
    outbox.destroy();
  });

  it("refuses fresh-key retry on indeterminate 409 outcomes and clears cached reads", async () => {
    const storage = new MemoryOfflineStorage("user-indeterminate", false);
    await storage.putCache({ key: "/api/items", data: { stale: true }, cachedAt: Date.now() });
    const fetchMock = vi.fn(async () =>
      jsonResp(
        { error: "previous request had an indeterminate outcome" },
        409,
        { "idempotency-outcome": "indeterminate" },
      ),
    );
    const outbox = new OfflineOutbox(storage, { fetchImpl: fetchMock });
    await outbox.init();

    const item = await outbox.enqueue({ method: "POST", path: "/api/items", label: "Create" });
    await outbox.flush();

    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(await storage.getCache("/api/items")).toBeNull();
    const snap = outbox.getSnapshot();
    expect(snap.items[0].status).toBe("failed");
    expect(snap.items[0].indeterminate).toBe(true);

    // Clicking Retry MUST NOT rotate the idempotency key or resubmit.
    await outbox.retryItem(item.id);
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(outbox.getSnapshot().items[0].idempotencyKey).toBe(item.idempotencyKey);
    outbox.destroy();
  });

  it("compares persisted status and idempotency key before discarding so stale tabs cannot delete retried work", async () => {
    const storageA = new MemoryOfflineStorage("user-discard-race", false);
    const storageB = new MemoryOfflineStorage("user-discard-race", false);
    let resolveRetry!: (resp: Response) => void;
    let attempt = 0;

    const tabA = new OfflineOutbox(storageA, {
      fetchImpl: async () => {
        attempt += 1;
        if (attempt === 1) return jsonResp({ error: "conflict" }, 409);
        return new Promise<Response>((resolve) => (resolveRetry = resolve));
      },
    });
    const onDiscardedB = vi.fn();
    const tabB = new OfflineOutbox(storageB, { onItemDiscarded: onDiscardedB });
    await tabA.init();
    await tabB.init();

    const item = await tabA.enqueue({ lane: "task:1", method: "PATCH", path: "/api/tasks/1", label: "Edit" });
    await tabA.flush();
    await tabB.reloadFromStorage();
    expect(tabB.getSnapshot().items[0].status).toBe("conflict");

    // Tab B still holds its stale conflict snapshot when storage is updated by another tab
    // (e.g. retried to pending with a rotated idempotencyKey before BroadcastChannel arrives).
    await storageA.updateOutboxIf(
      item.id,
      () => true,
      (cur) => ({ ...cur, status: "pending", idempotencyKey: "rotated-key-from-tab-a" }),
    );
    await tabB.discardItem(item.id);
    expect(onDiscardedB).not.toHaveBeenCalled();
    expect(await storageA.listOutbox()).toHaveLength(1);
    expect((await storageA.listOutbox())[0].idempotencyKey).toBe("rotated-key-from-tab-a");

    // Restore conflict and let Tab A actively retry into syncing; Tab B still cannot discard syncing work.
    await storageA.updateOutboxIf(
      item.id,
      () => true,
      (cur) => ({ ...cur, status: "conflict" }),
    );
    const retryPromise = tabA.retryItem(item.id);
    await new Promise((r) => setTimeout(r, 15));

    await tabB.discardItem(item.id);
    expect(onDiscardedB).not.toHaveBeenCalled();
    expect(await storageA.listOutbox()).toHaveLength(1);
    expect((await storageA.listOutbox())[0].status).toBe("syncing");

    resolveRetry(jsonResp({ ok: true }, 200));
    await retryPromise;
    expect(await storageA.listOutbox()).toEqual([]);

    tabA.destroy();
    tabB.destroy();
  });

  it("schedules the earliest lane retry deadline when another lane gets a longer Retry-After", async () => {
    vi.useFakeTimers();
    try {
      const storage = new MemoryOfflineStorage("user-earliest-wake", false);
      const calls: string[] = [];
      let laneACalls = 0;

      const outbox = new OfflineOutbox(storage, {
        fetchImpl: async (input) => {
          const path = new URL(String(input), "http://localhost").pathname;
          calls.push(path);
          if (path === "/api/lane-a") {
            laneACalls += 1;
            if (laneACalls === 1) {
              return jsonResp({ error: "retry soon" }, 503, { "Retry-After": "2" });
            }
            return jsonResp({ ok: true }, 200);
          }
          return jsonResp({ error: "retry later" }, 503, { "Retry-After": "300" });
        },
      });
      await outbox.init();

      await outbox.enqueue({ lane: "lane-a", method: "POST", path: "/api/lane-a", label: "Lane A" });
      await outbox.flush();
      expect(calls).toEqual(["/api/lane-a"]);

      // Enqueue lane B while lane A is in a 2s cooldown; lane B gets 300s Retry-After.
      await outbox.enqueue({ lane: "lane-b", method: "POST", path: "/api/lane-b", label: "Lane B" });
      await outbox.flush();
      expect(calls).toEqual(["/api/lane-a", "/api/lane-b"]);

      // Advancing 2.1s must wake lane A even though lane B's Retry-After is 300s.
      await vi.advanceTimersByTimeAsync(2100);
      expect(calls).toEqual(["/api/lane-a", "/api/lane-b", "/api/lane-a"]);
      expect(outbox.getSnapshot().items.map((i) => i.lane)).toEqual(["lane-b"]);
      outbox.destroy();
    } finally {
      vi.useRealTimers();
    }
  });

  it("buffers 2xx response bodies before deleting outbox items and retries with same key if body read fails", async () => {
    const storage = new MemoryOfflineStorage("user-2xx-body-fail", false);
    const seenKeys: string[] = [];
    let attempt = 0;
    const syncedBodies: unknown[] = [];

    const outbox = new OfflineOutbox(storage, {
      onItemSynced: (_item, resp) => {
        void resp.json().then((d) => syncedBodies.push(d));
      },
      fetchImpl: async (_input, init) => {
        attempt += 1;
        seenKeys.push(new Headers(init?.headers).get("Idempotency-Key") ?? "");
        if (attempt === 1) {
          return {
            ok: true,
            status: 201,
            statusText: "Created",
            headers: new Headers({ "Content-Type": "application/json" }),
            body: { cancel: vi.fn(async () => {}) },
            arrayBuffer: () => Promise.reject(new TypeError("network stream dropped")),
          } as unknown as Response;
        }
        return jsonResp({ id: "task-9", updatedAt: "2026-11-30T00:00:00Z" }, 201);
      },
    });
    await outbox.init();

    const item = await outbox.enqueue({ method: "POST", path: "/api/tasks", label: "Create" });
    await outbox.flush();

    // First attempt failed reading 2xx body -> item retained with same key for idempotent replay.
    expect(outbox.getSnapshot().items).toHaveLength(1);
    expect(outbox.getSnapshot().items[0].status).toBe("pending");
    expect(outbox.getSnapshot().items[0].idempotencyKey).toBe(item.idempotencyKey);

    await storage.updateOutboxIf(
      item.id,
      () => true,
      (cur) => ({ ...cur, nextRetryAt: undefined }),
    );
    await outbox.flush();
    await new Promise((r) => setTimeout(r, 10));

    expect(seenKeys).toEqual([item.idempotencyKey, item.idempotencyKey]);
    expect(outbox.getSnapshot().items).toEqual([]);
    expect(syncedBodies).toEqual([{ id: "task-9", updatedAt: "2026-11-30T00:00:00Z" }]);
    outbox.destroy();
  });

  it("keeps using MemoryOfflineStorage on openOfflineStorage while unsynced memory writes exist", async () => {
    const mem = new MemoryOfflineStorage("user-mem-reopen", true);
    await mem.appendOutbox({
      id: "mem-keep-1",
      lane: "global",
      method: "POST",
      path: "/api/items",
      label: "Pending in memory",
      idempotencyKey: "k-mem-keep-1",
      status: "pending",
      attempts: 0,
      createdAt: Date.now(),
      updatedAt: Date.now(),
    });

    const reopened = await openOfflineStorage("user-mem-reopen");
    expect(reopened.degraded).toBe(true);
    expect((await reopened.listOutbox()).map((i) => i.id)).toEqual(["mem-keep-1"]);

    // Once drained, reopening switches back to IndexedDB cleanly.
    await reopened.deleteOutbox("mem-keep-1");
    reopened.close();
    const idbReopened = await openOfflineStorage("user-mem-reopen");
    expect(idbReopened.degraded).toBe(false);
    idbReopened.close();
  });
});

describe("IndexedDB storage & Cloudflare Access error normalization", () => {
  it("persists across reopen, evicts only read_cache on QuotaExceededError, and falls back degraded when IDB is absent", async () => {
    const s1 = await openOfflineStorage("idb-user");
    expect(s1.degraded).toBe(false);
    await s1.putCache({ key: "/api/k1", data: { v: 1 }, cachedAt: 100 });
    const added = await s1.appendOutbox({
      id: "ob-keep",
      lane: "global",
      method: "POST",
      path: "/api/tasks",
      label: "Keep",
      idempotencyKey: "k-1",
      status: "pending",
      attempts: 0,
      createdAt: 100,
      updatedAt: 100,
    });
    expect(added.seq).toBe(1);

    // QuotaExceededError clears read_cache and retries put, leaving outbox untouched.
    injectNextCacheQuotaError();
    await s1.putCache({ key: "/api/k2", data: { v: 2 }, cachedAt: 200 });
    expect(await s1.getCache("/api/k1")).toBeNull();
    expect((await s1.getCache<{ v: number }>("/api/k2"))?.data).toEqual({ v: 2 });
    expect(await s1.listOutbox()).toHaveLength(1);
    s1.close();

    // Reopen sees persisted data; deleteUserOfflineDatabase wipes it.
    const s2 = await openOfflineStorage("idb-user");
    expect(await s2.listOutbox()).toHaveLength(1);
    s2.close();
    await deleteUserOfflineDatabase("idb-user");
    const s3 = await openOfflineStorage("idb-user");
    expect(await s3.listOutbox()).toEqual([]);
    s3.close();

    // Absent indexedDB marks fallback storage degraded.
    const savedIdb = globalThis.indexedDB;
    try {
      Object.defineProperty(globalThis, "indexedDB", {
        configurable: true,
        writable: true,
        value: undefined,
      });
      const fallback = await openOfflineStorage("no-idb-user");
      expect(fallback.degraded).toBe(true);
    } finally {
      Object.defineProperty(globalThis, "indexedDB", {
        configurable: true,
        writable: true,
        value: savedIdb,
      });
    }
  });

  it("normalizes Cloudflare Access opaqueredirect into a non-empty API error", async () => {
    vi.spyOn(globalThis, "fetch").mockResolvedValue({
      type: "opaqueredirect",
      status: 0,
      ok: false,
      headers: new Headers(),
      text: async () => "",
    } as unknown as Response);

    const { error, response } = await api.DELETE("/api/tokens/{id}", {
      params: { path: { id: "tok-1" } },
    });
    expect(Boolean(error)).toBe(true);
    expect(error?.error).toContain("Cloudflare Access");
    expect(isCloudflareAccessRedirect(response)).toBe(true);
    vi.restoreAllMocks();
  });
});
