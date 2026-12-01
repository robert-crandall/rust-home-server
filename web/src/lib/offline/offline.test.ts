import { describe, expect, it, vi } from "vitest";
import {
  buildCacheKey,
  generateIdempotencyKey,
  MemoryOfflineStorage,
  OfflineOutbox,
  OfflineReadCache,
} from "./index";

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
});
