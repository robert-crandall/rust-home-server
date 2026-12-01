import { describe, expect, it, vi } from "vitest";
import {
  createServiceWorkerHandlers,
  shouldBypassPath,
  type SwCacheLike,
  type SwCacheStorageLike,
} from "./sw-core";

function createFakeCaches() {
  const stores = new Map<string, Map<string, Response>>();
  const cachesApi: SwCacheStorageLike = {
    async open(name: string): Promise<SwCacheLike> {
      let store = stores.get(name);
      if (!store) {
        store = new Map();
        stores.set(name, store);
      }
      return {
        async put(key, resp) {
          store!.set(key, resp);
        },
        async match(key) {
          return store!.get(key);
        },
      };
    },
    async keys() {
      return Array.from(stores.keys());
    },
    async delete(name) {
      return stores.delete(name);
    },
  };
  return { cachesApi, stores };
}

describe("service worker core handlers", () => {
  const config = {
    cachePrefix: "rust-home-server-shell-",
    buildHash: "abc123",
    precacheUrls: [
      "/index.html",
      "/manifest.webmanifest",
      "/theme.js",
      "/assets/index-1.js",
    ],
    origin: "https://app.example.com",
  };

  it("bypasses API, healthz, sw.js, and Cloudflare Access /cdn-cgi paths", () => {
    expect(shouldBypassPath("/api")).toBe(true);
    expect(shouldBypassPath("/api/auth/me")).toBe(true);
    expect(shouldBypassPath("/healthz")).toBe(true);
    expect(shouldBypassPath("/sw.js")).toBe(true);
    expect(shouldBypassPath("/cdn-cgi/access/login")).toBe(true);
    expect(shouldBypassPath("/cdn-cgi/access/logout")).toBe(true);

    expect(shouldBypassPath("/")).toBe(false);
    expect(shouldBypassPath("/index.html")).toBe(false);
    expect(shouldBypassPath("/assets/app.js")).toBe(false);
  });

  it("precaches shell and assets atomically and rejects HTML poisoning of non-HTML assets", async () => {
    const { cachesApi, stores } = createFakeCaches();
    const handlers = createServiceWorkerHandlers(config);

    await handlers.handleInstall(cachesApi, async (input, init) => {
      expect(init?.redirect).toBe("error");
      expect(init?.cache).toBe("reload");
      const url = String(input);
      const ct = url === "/index.html" ? "text/html; charset=utf-8" : "application/javascript";
      return new Response(`body:${url}`, { status: 200, headers: { "Content-Type": ct } });
    });

    const bucket = stores.get("rust-home-server-shell-abc123")!;
    expect(bucket.has("/index.html")).toBe(true);
    expect(bucket.has("/")).toBe(true);
    expect(bucket.has("/assets/index-1.js")).toBe(true);

    // Reject if a non-HTML asset accidentally returns text/html (e.g. login page).
    const { cachesApi: badCaches } = createFakeCaches();
    await expect(
      handlers.handleInstall(badCaches, async () => {
        return new Response("<html>login</html>", {
          status: 200,
          headers: { "Content-Type": "text/html" },
        });
      }),
    ).rejects.toThrow(/Unexpected HTML response/);
  });

  it("prunes only old prefix caches on activate and claims clients", async () => {
    const { cachesApi, stores } = createFakeCaches();
    stores.set("rust-home-server-shell-oldhash", new Map());
    stores.set("rust-home-server-shell-abc123", new Map());
    stores.set("unrelated-cache", new Map());

    const claim = vi.fn(async () => {});
    const handlers = createServiceWorkerHandlers(config);
    await handlers.handleActivate(cachesApi, { claim });

    expect(stores.has("rust-home-server-shell-oldhash")).toBe(false);
    expect(stores.has("rust-home-server-shell-abc123")).toBe(true);
    expect(stores.has("unrelated-cache")).toBe(true);
    expect(claim).toHaveBeenCalledTimes(1);
  });

  it("serves cached shell for navigations, cached assets, and bypasses API/CF paths", async () => {
    const { cachesApi } = createFakeCaches();
    const handlers = createServiceWorkerHandlers(config);
    await handlers.handleInstall(cachesApi, async (input) => {
      const url = String(input);
      const ct = url === "/index.html" ? "text/html" : "application/javascript";
      return new Response(`cached:${url}`, { status: 200, headers: { "Content-Type": ct } });
    });

    const netFetch = vi.fn(async () => new Response("network"));

    // Navigation serves cached shell offline without hitting network.
    const navReq = {
      method: "GET",
      url: "https://app.example.com/settings",
      mode: "navigate",
    } as Request;
    const navPromise = handlers.resolveFetch(navReq, cachesApi, netFetch);
    expect(navPromise).not.toBeNull();
    expect(await (await navPromise!).text()).toBe("cached:/index.html");
    expect(netFetch).not.toHaveBeenCalled();

    // Precached asset serves from cache.
    const assetReq = new Request("https://app.example.com/assets/index-1.js");
    const assetPromise = handlers.resolveFetch(assetReq, cachesApi, netFetch);
    expect(await (await assetPromise!).text()).toBe("cached:/assets/index-1.js");

    // API and /cdn-cgi/* return null (bypassed).
    expect(
      handlers.resolveFetch(new Request("https://app.example.com/api/auth/me"), cachesApi, netFetch),
    ).toBeNull();
    expect(
      handlers.resolveFetch(
        new Request("https://app.example.com/cdn-cgi/access/login"),
        cachesApi,
        netFetch,
      ),
    ).toBeNull();
  });

  it("triggers skipWaiting only on SKIP_WAITING message", () => {
    const handlers = createServiceWorkerHandlers(config);
    const skip = vi.fn();
    handlers.handleMessage({ type: "OTHER" }, skip);
    expect(skip).not.toHaveBeenCalled();
    handlers.handleMessage({ type: "SKIP_WAITING" }, skip);
    expect(skip).toHaveBeenCalledTimes(1);
  });
});
