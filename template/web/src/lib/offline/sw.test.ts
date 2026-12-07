import { describe, expect, it, vi } from "vitest";
import {
  createServiceWorkerHandlers,
  shouldBypassPath,
  type SwCacheLike,
  type SwCacheStorageLike,
  type SwNotificationOptions,
} from "./sw-core";
import { registerAppServiceWorker, registerServiceWorker } from "./sw-register";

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
    cachePrefix: "home-app-shell-",
    buildHash: "abc123",
    precacheUrls: [
      "/index.html",
      "/manifest.webmanifest",
      "/theme.js",
      "/assets/index-1.js",
    ],
    origin: "https://app.example.com",
  };

  it("bypasses API, healthz, sw.js, Cloudflare Access /cdn-cgi, and /oauth2 paths", () => {
    expect(shouldBypassPath("/api")).toBe(true);
    expect(shouldBypassPath("/api/auth/me")).toBe(true);
    expect(shouldBypassPath("/healthz")).toBe(true);
    expect(shouldBypassPath("/sw.js")).toBe(true);
    expect(shouldBypassPath("/cdn-cgi/access/login")).toBe(true);
    expect(shouldBypassPath("/cdn-cgi/access/logout")).toBe(true);
    expect(shouldBypassPath("/oauth2")).toBe(true);
    expect(shouldBypassPath("/oauth2/sign_in")).toBe(true);
    expect(shouldBypassPath("/oauth2/sign_out")).toBe(true);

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

    const bucket = stores.get("home-app-shell-abc123")!;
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

    // Reject if an asset's bytes do not match its build integrity hash and clean up the partial cache.
    const { cachesApi: mismatchCaches, stores: mismatchStores } = createFakeCaches();
    const verifiedHandlers = createServiceWorkerHandlers({
      ...config,
      precacheUrls: ["/index.html", "/assets/index-1.js"],
      precacheIntegrity: {
        "/index.html": "0".repeat(64),
      },
    });
    await expect(
      verifiedHandlers.handleInstall(mismatchCaches, async (input) => {
        const url = String(input);
        const ct = url === "/index.html" ? "text/html" : "application/javascript";
        return new Response(`body:${url}`, { status: 200, headers: { "Content-Type": ct } });
      }),
    ).rejects.toThrow(/Precache integrity mismatch/);
    expect(mismatchStores.has("home-app-shell-abc123")).toBe(false);
  });

  it("prunes only old prefix caches on activate and claims clients", async () => {
    const { cachesApi, stores } = createFakeCaches();
    stores.set("home-app-shell-oldhash", new Map());
    stores.set("home-app-shell-abc123", new Map());
    stores.set("unrelated-cache", new Map());

    const claim = vi.fn(async () => {});
    const handlers = createServiceWorkerHandlers(config);
    await handlers.handleActivate(cachesApi, { claim });

    expect(stores.has("home-app-shell-oldhash")).toBe(false);
    expect(stores.has("home-app-shell-abc123")).toBe(true);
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

  it("registers /sw.js with updateViaCache none and reloads once only after user confirms waiting update", async () => {
    const listeners = new Map<string, Array<() => void>>();
    const postMessage = vi.fn();
    const reload = vi.fn();
    const waitingWorker = { postMessage } as unknown as ServiceWorker;
    const registerMock = vi.fn(async () => ({
      waiting: waitingWorker,
      installing: null,
      addEventListener: vi.fn(),
      update: vi.fn(async () => {}),
    }));

    const swContainer = {
      controller: {},
      register: registerMock,
      addEventListener(event: string, cb: () => void) {
        listeners.set(event, [...(listeners.get(event) ?? []), cb]);
      },
    };
    const originalSw = Object.getOwnPropertyDescriptor(navigator, "serviceWorker");
    let capturedApply: (() => void) | undefined;

    try {
      Object.defineProperty(navigator, "serviceWorker", {
        configurable: true,
        value: swContainer,
      });

      registerServiceWorker({ force: true, onReload: reload });
      await new Promise((r) => setTimeout(r, 10));

      expect(registerMock).toHaveBeenCalledWith("/sw.js", { updateViaCache: "none" });
      // Unexpected controllerchange before user confirmation does NOT auto-reload.
      for (const cb of listeners.get("controllerchange") ?? []) cb();
      expect(reload).not.toHaveBeenCalled();

      // Simulate user clicking Reload via store applySwUpdate hook -> posts SKIP_WAITING.
      // Read the registered callback by invoking the exported store helper via a minimal mount.
      const { mount, unmount } = await import("svelte");
      const { default: ProviderHarness } = await import("../../test/ProviderHarness.svelte");
      const host = document.createElement("div");
      document.body.appendChild(host);
      const app = mount(ProviderHarness, {
        target: host,
        props: {
          provider: "offline",
          userId: "sw-user",
          verified: true,
          onOffline: (offline) => {
            capturedApply = offline.applySwUpdate;
          },
        },
      });
      await new Promise((r) => setTimeout(r, 10));
      capturedApply?.();
      expect(postMessage).toHaveBeenCalledWith({ type: "SKIP_WAITING" });

      for (const cb of listeners.get("controllerchange") ?? []) cb();
      for (const cb of listeners.get("controllerchange") ?? []) cb();
      expect(reload).toHaveBeenCalledTimes(1);
      unmount(app);
    } finally {
      if (originalSw) {
        Object.defineProperty(navigator, "serviceWorker", originalSw);
      } else {
        delete (navigator as unknown as Record<string, unknown>).serviceWorker;
      }
    }
  });

  it("blocks SW update reload while MemoryOfflineStorage holds unsynced mutations unless explicitly confirmed", async () => {
    const postMessage = vi.fn();
    const reload = vi.fn();
    const waitingWorker = { postMessage } as unknown as ServiceWorker;
    const swContainer = {
      controller: {},
      register: vi.fn(async () => ({
        waiting: waitingWorker,
        installing: null,
        addEventListener: vi.fn(),
        update: vi.fn(async () => {}),
      })),
      addEventListener: vi.fn(),
    };
    const originalSw = Object.getOwnPropertyDescriptor(navigator, "serviceWorker");

    try {
      Object.defineProperty(navigator, "serviceWorker", {
        configurable: true,
        value: swContainer,
      });

      const { MemoryOfflineStorage } = await import("./storage");
      const { triggerSwUpdate } = await import("./store.svelte");

      const mem = new MemoryOfflineStorage("degraded-user", true);
      await mem.appendOutbox({
        id: "mem-1",
        lane: "global",
        method: "POST",
        path: "/api/items",
        label: "In memory",
        idempotencyKey: "k-mem-1",
        status: "pending",
        attempts: 0,
        createdAt: Date.now(),
        updatedAt: Date.now(),
      });

      registerServiceWorker({ force: true, onReload: reload });
      await new Promise((r) => setTimeout(r, 10));

      const confirmSpy = vi.spyOn(window, "confirm").mockReturnValueOnce(false);
      expect(triggerSwUpdate()).toBe(false);
      expect(confirmSpy).toHaveBeenCalledTimes(1);
      expect(postMessage).not.toHaveBeenCalled();

      confirmSpy.mockReturnValueOnce(true);
      expect(triggerSwUpdate()).toBe(true);
      expect(confirmSpy).toHaveBeenCalledTimes(2);
      expect(postMessage).toHaveBeenCalledWith({ type: "SKIP_WAITING" });
      confirmSpy.mockRestore();
    } finally {
      if (originalSw) {
        Object.defineProperty(navigator, "serviceWorker", originalSw);
      } else {
        delete (navigator as unknown as Record<string, unknown>).serviceWorker;
      }
    }
  });

  it("observes an already-installing worker when register() resolves", async () => {
    const stateListeners: Array<() => void> = [];
    const installingWorker = {
      state: "installing",
      postMessage: vi.fn(),
      addEventListener(event: string, cb: () => void) {
        if (event === "statechange") stateListeners.push(cb);
      },
    } as unknown as ServiceWorker;
    const swContainer = {
      controller: {},
      register: vi.fn(async () => ({
        waiting: null,
        installing: installingWorker,
        addEventListener: vi.fn(),
        update: vi.fn(async () => {}),
      })),
      addEventListener: vi.fn(),
    };
    const originalSw = Object.getOwnPropertyDescriptor(navigator, "serviceWorker");

    try {
      Object.defineProperty(navigator, "serviceWorker", {
        configurable: true,
        value: swContainer,
      });

      const { isSwUpdateReady } = await import("./store.svelte");
      registerServiceWorker({ force: true, onReload: vi.fn() });
      await new Promise((r) => setTimeout(r, 10));
      expect(isSwUpdateReady()).toBe(false);

      (installingWorker as unknown as { state: string }).state = "installed";
      for (const cb of stateListeners) cb();
      expect(isSwUpdateReady()).toBe(true);
    } finally {
      if (originalSw) {
        Object.defineProperty(navigator, "serviceWorker", originalSw);
      } else {
        delete (navigator as unknown as Record<string, unknown>).serviceWorker;
      }
    }
  });

  it("attaches update tracking once when recovery registration succeeds after boot failure", async () => {
    const updateListeners: Array<() => void> = [];
    const stateListeners: Array<() => void> = [];
    const postMessage = vi.fn();
    const installingWorker = {
      state: "installing",
      postMessage,
      addEventListener(event: string, cb: () => void) {
        if (event === "statechange") stateListeners.push(cb);
      },
    } as unknown as ServiceWorker;
    const recoveredReg = {
      active: {},
      waiting: null,
      installing: null as ServiceWorker | null,
      update: vi.fn(async () => {}),
      addEventListener(event: string, cb: () => void) {
        if (event === "updatefound") updateListeners.push(cb);
      },
    } as unknown as ServiceWorkerRegistration;

    let attempts = 0;
    const registerMock = vi.fn(async () => {
      attempts += 1;
      if (attempts === 1) throw new Error("transient boot failure");
      return recoveredReg;
    });
    const swContainer = {
      controller: {},
      register: registerMock,
      addEventListener: vi.fn(),
    };
    const originalSw = Object.getOwnPropertyDescriptor(navigator, "serviceWorker");

    try {
      Object.defineProperty(navigator, "serviceWorker", {
        configurable: true,
        value: swContainer,
      });

      const { triggerSwUpdate } = await import("./store.svelte");
      registerServiceWorker({ force: true, onReload: vi.fn() });
      await new Promise((r) => setTimeout(r, 10));

      const first = await registerAppServiceWorker({ force: true });
      const second = await registerAppServiceWorker({ force: true });
      expect(first).toBe(recoveredReg);
      expect(second).toBe(recoveredReg);
      expect(updateListeners).toHaveLength(1);

      (recoveredReg as unknown as { installing: ServiceWorker }).installing = installingWorker;
      updateListeners[0]!();
      (installingWorker as unknown as { state: string }).state = "installed";
      stateListeners[0]!();
      expect(triggerSwUpdate()).toBe(true);
      expect(postMessage).toHaveBeenCalledWith({ type: "SKIP_WAITING" });
    } finally {
      if (originalSw) {
        Object.defineProperty(navigator, "serviceWorker", originalSw);
      } else {
        delete (navigator as unknown as Record<string, unknown>).serviceWorker;
      }
    }
  });

  it("handles push payloads: omits empty body for iOS, drops expired pushes, and survives malformed JSON", async () => {
    const handlers = createServiceWorkerHandlers({
      cachePrefix: "home-app-shell-",
      buildHash: "push123",
      precacheUrls: ["/index.html"],
      origin: "https://app.example.com",
    });

    const showNotification = vi.fn(
      async (_title: string, _options: SwNotificationOptions) => {},
    );
    const registration = { showNotification };

    // Valid notification with body and tag.
    await handlers.handlePush(
      {
        json: () => ({
          title: "Reminder",
          body: "Check backup",
          url: "/tasks",
          tag: "daily",
          expiresAt: 2000,
        }),
      },
      registration,
      1999 * 1000,
    );
    expect(showNotification).toHaveBeenCalledTimes(1);
    expect(showNotification).toHaveBeenLastCalledWith("Reminder", {
      body: "Check backup",
      tag: "daily",
      renotify: true,
      data: { url: "/tasks" },
      icon: "/icon-192.png",
      badge: "/icon-192.png",
    });

    // Empty / whitespace body omits the `body` property completely (no iOS blank row).
    await handlers.handlePush(
      {
        json: () => ({
          title: "Title only",
          body: "   ",
        }),
      },
      registration,
      1000 * 1000,
    );
    const secondOpts = showNotification.mock.calls[1]?.[1] ?? {};
    expect("body" in secondOpts).toBe(false);
    expect(secondOpts.renotify).toBe(false);
    expect(secondOpts.data).toEqual({ url: "/" });

    // Late push at exact boundary (`now / 1000 === expiresAt`) and past boundary are dropped.
    showNotification.mockClear();
    await handlers.handlePush(
      { json: () => ({ title: "Late", expiresAt: 2000 }) },
      registration,
      2000 * 1000,
    );
    await handlers.handlePush(
      { json: () => ({ title: "Later", expiresAt: 2000 }) },
      registration,
      2005 * 1000,
    );
    expect(showNotification).not.toHaveBeenCalled();

    // Malformed JSON falls back to default title cleanly.
    await handlers.handlePush(
      {
        json: () => {
          throw new SyntaxError("bad json");
        },
      },
      registration,
      1000 * 1000,
    );
    expect(showNotification).toHaveBeenCalledTimes(1);
    expect(showNotification.mock.calls[0]?.[0]).toBe("Home App");
  });

  it("handles notification clicks: clamps unsafe URLs, focuses/navigates existing windows, or opens a new window", async () => {
    const handlers = createServiceWorkerHandlers({
      cachePrefix: "home-app-shell-",
      buildHash: "click123",
      precacheUrls: ["/index.html"],
      origin: "https://app.example.com",
    });

    // Exact URL match focuses without navigating.
    const close1 = vi.fn();
    const exactFocus = vi.fn(async () => {});
    const exactNavigate = vi.fn(async () => {});
    const openWindow1 = vi.fn(async () => {});
    await handlers.handleNotificationClick(
      { data: { url: "/settings" }, close: close1 },
      {
        claim: async () => {},
        matchAll: async () => [
          {
            url: "https://app.example.com/settings",
            focus: exactFocus,
            navigate: exactNavigate,
          },
        ],
        openWindow: openWindow1,
      },
    );
    expect(close1).toHaveBeenCalledTimes(1);
    expect(exactFocus).toHaveBeenCalledTimes(1);
    expect(exactNavigate).not.toHaveBeenCalled();
    expect(openWindow1).not.toHaveBeenCalled();

    // Cross-origin and bypassed `/api/*` URLs clamp to `/` and open a window when none exist.
    const openWindow2 = vi.fn(async () => {});
    await handlers.handleNotificationClick(
      { data: { url: "https://evil.example.net/phish" }, close: vi.fn() },
      {
        claim: async () => {},
        matchAll: async () => [],
        openWindow: openWindow2,
      },
    );
    expect(openWindow2).toHaveBeenLastCalledWith("https://app.example.com/");

    await handlers.handleNotificationClick(
      { data: { url: "/api/auth/logout" }, close: vi.fn() },
      {
        claim: async () => {},
        matchAll: async () => [],
        openWindow: openWindow2,
      },
    );
    expect(openWindow2).toHaveBeenLastCalledWith("https://app.example.com/");

    // Existing same-origin window on another path navigates then focuses; falls back to openWindow if navigate throws.
    const navFocus = vi.fn(async () => {});
    const navFn = vi.fn(async () => {});
    await handlers.handleNotificationClick(
      { data: { url: "/items/42" }, close: vi.fn() },
      {
        claim: async () => {},
        matchAll: async () => [
          {
            url: "https://app.example.com/",
            focus: navFocus,
            navigate: navFn,
          },
        ],
        openWindow: vi.fn(async () => {}),
      },
    );
    expect(navFn).toHaveBeenCalledWith("https://app.example.com/items/42");
    expect(navFocus).toHaveBeenCalledTimes(1);

    const fallbackOpen = vi.fn(async () => {});
    await handlers.handleNotificationClick(
      { data: { url: "/items/42" }, close: vi.fn() },
      {
        claim: async () => {},
        matchAll: async () => [
          {
            url: "https://app.example.com/",
            focus: async () => {
              throw new Error("cannot focus");
            },
            navigate: async () => {
              throw new Error("cannot navigate");
            },
          },
        ],
        openWindow: fallbackOpen,
      },
    );
    expect(fallbackOpen).toHaveBeenCalledWith("https://app.example.com/items/42");
  });
});
