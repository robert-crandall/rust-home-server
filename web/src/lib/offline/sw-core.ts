/**
 * Pure, import-free Service Worker core logic.
 * Unit-tested directly in Vitest and transformed into a classic-script IIFE
 * at `web/build/sw.js` by `web/vite.config.ts` during `bun run build`.
 */

export interface SwConfig {
  cachePrefix: string;
  buildHash: string;
  precacheUrls: string[];
  precacheIntegrity?: Record<string, string>;
  origin: string;
}

async function sha256Hex(buffer: ArrayBuffer): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", buffer);
  return Array.from(new Uint8Array(digest), (b) => b.toString(16).padStart(2, "0")).join(
    "",
  );
}

export interface SwCacheLike {
  put(request: string, response: Response): Promise<void>;
  match(request: string): Promise<Response | undefined>;
}

export interface SwCacheStorageLike {
  open(name: string): Promise<SwCacheLike>;
  keys(): Promise<string[]>;
  delete(name: string): Promise<boolean>;
}

export interface SwWindowClientLike {
  url: string;
  focus(): Promise<unknown>;
  navigate?(url: string): Promise<unknown>;
}

export interface SwClientsLike {
  claim(): Promise<void>;
  matchAll?(options?: {
    type?: string;
    includeUncontrolled?: boolean;
  }): Promise<SwWindowClientLike[]>;
  openWindow?(url: string): Promise<unknown>;
}

export interface SwPushDataLike {
  json(): unknown;
}

export interface SwNotificationOptions {
  body?: string;
  tag?: string;
  renotify?: boolean;
  data: { url: string };
  icon: string;
  badge: string;
}

export interface SwRegistrationLike {
  showNotification(title: string, options: SwNotificationOptions): Promise<void>;
}

export interface SwNotificationLike {
  data?: { url?: unknown } | null;
  close(): void;
}

export type SwFetchFn = (
  input: RequestInfo | URL,
  init?: RequestInit,
) => Promise<Response>;

export function shouldBypassPath(pathname: string): boolean {
  return (
    pathname === "/api" ||
    pathname.startsWith("/api/") ||
    pathname === "/healthz" ||
    pathname === "/sw.js" ||
    pathname.startsWith("/cdn-cgi/") ||
    pathname === "/oauth2" ||
    pathname.startsWith("/oauth2/")
  );
}

export function createServiceWorkerHandlers(config: SwConfig) {
  const cacheName = `${config.cachePrefix}${config.buildHash}`;
  const precacheSet = new Set(config.precacheUrls);

  async function handleInstall(
    cachesApi: SwCacheStorageLike,
    fetchFn: SwFetchFn,
  ): Promise<void> {
    const cache = await cachesApi.open(cacheName);
    try {
      for (const url of config.precacheUrls) {
        const response = await fetchFn(url, {
          cache: "reload",
          credentials: "same-origin",
          redirect: "error",
        });
        if (!response.ok) {
          throw new Error(`Precache failed for ${url}: HTTP ${response.status}`);
        }
        const isHtmlTarget = url === "/" || url === "/index.html";
        const contentType = (response.headers.get("content-type") ?? "").toLowerCase();
        if (!isHtmlTarget && contentType.includes("text/html")) {
          throw new Error(`Unexpected HTML response while precaching ${url}`);
        }
        const expectedHash = config.precacheIntegrity?.[url];
        if (expectedHash) {
          const actualHash = await sha256Hex(await response.clone().arrayBuffer());
          if (actualHash !== expectedHash) {
            throw new Error(`Precache integrity mismatch for ${url}`);
          }
        }
        await cache.put(url, response.clone());
        if (url === "/index.html") {
          await cache.put("/", response);
        }
      }
    } catch (err) {
      await cachesApi.delete(cacheName);
      throw err;
    }
  }

  async function handleActivate(
    cachesApi: SwCacheStorageLike,
    clientsApi: SwClientsLike,
  ): Promise<void> {
    const keys = await cachesApi.keys();
    await Promise.all(
      keys
        .filter((k) => k.startsWith(config.cachePrefix) && k !== cacheName)
        .map((k) => cachesApi.delete(k)),
    );
    await clientsApi.claim();
  }

  function resolveFetch(
    request: Request,
    cachesApi: SwCacheStorageLike,
    fetchFn: SwFetchFn,
  ): Promise<Response> | null {
    if (request.method !== "GET") return null;
    const url = new URL(request.url, config.origin);
    if (url.origin !== config.origin) return null;
    if (shouldBypassPath(url.pathname)) return null;

    if (request.mode === "navigate") {
      return (async () => {
        const cache = await cachesApi.open(cacheName);
        const cachedShell = (await cache.match("/index.html")) ?? (await cache.match("/"));
        if (cachedShell) return cachedShell;
        return fetchFn(request);
      })();
    }

    if (precacheSet.has(url.pathname) || url.pathname.startsWith("/assets/")) {
      return (async () => {
        const cache = await cachesApi.open(cacheName);
        const cached = await cache.match(url.pathname);
        if (cached) return cached;
        return fetchFn(request);
      })();
    }

    return null;
  }

  function handleMessage(data: unknown, skipWaiting: () => void): void {
    if (
      data &&
      typeof data === "object" &&
      (data as { type?: unknown }).type === "SKIP_WAITING"
    ) {
      skipWaiting();
    }
  }

  function resolveNotificationUrl(rawUrl: unknown): string {
    const fallback = new URL("/", config.origin).href;
    if (typeof rawUrl !== "string" || !rawUrl.trim()) {
      return fallback;
    }
    try {
      const resolved = new URL(rawUrl, config.origin);
      if (resolved.origin !== config.origin || shouldBypassPath(resolved.pathname)) {
        return fallback;
      }
      return resolved.href;
    } catch {
      return fallback;
    }
  }

  async function handlePush(
    data: SwPushDataLike | null | undefined,
    registration: SwRegistrationLike,
    nowMs: number = Date.now(),
  ): Promise<void> {
    let payload: Record<string, unknown> = {};
    if (data) {
      try {
        const parsed = data.json();
        if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) {
          payload = parsed as Record<string, unknown>;
        }
      } catch {
        payload = {};
      }
    }

    // Server clamps outbound TTL to `expiresAt - now` so late arrivals are rare;
    // drop any push that still arrives at or after `expiresAt` on-device.
    const expiresAt = payload.expiresAt;
    if (
      typeof expiresAt === "number" &&
      Number.isFinite(expiresAt) &&
      expiresAt > 0 &&
      nowMs / 1000 >= expiresAt
    ) {
      return;
    }

    const rawTitle = typeof payload.title === "string" ? payload.title.trim() : "";
    const title = rawTitle || "Rust Home Server";
    const rawTag = typeof payload.tag === "string" ? payload.tag.trim() : "";
    const rawUrl = typeof payload.url === "string" && payload.url.trim() ? payload.url : "/";
    const rawBody = typeof payload.body === "string" ? payload.body.trim() : "";

    const options: SwNotificationOptions = {
      tag: rawTag || undefined,
      renotify: Boolean(rawTag),
      data: { url: rawUrl },
      icon: "/icon-192.png",
      badge: "/icon-192.png",
    };
    // Omit `body` entirely when empty so iOS does not render a blank second row.
    if (rawBody) {
      options.body = rawBody;
    }

    await registration.showNotification(title, options);
  }

  async function handleNotificationClick(
    notification: SwNotificationLike,
    clientsApi: SwClientsLike,
  ): Promise<void> {
    notification.close();
    const targetUrl = resolveNotificationUrl(notification.data?.url);
    const allClients = (await clientsApi.matchAll?.({
      type: "window",
      includeUncontrolled: true,
    })) ?? [];
    const sameOriginClients = allClients.filter((client) => {
      try {
        return new URL(client.url).origin === config.origin;
      } catch {
        return false;
      }
    });

    const exact = sameOriginClients.find((client) => client.url === targetUrl);
    if (exact) {
      try {
        await exact.focus();
        return;
      } catch {
        await clientsApi.openWindow?.(targetUrl);
        return;
      }
    }

    if (sameOriginClients.length > 0) {
      const client = sameOriginClients[0];
      try {
        if (client.navigate) {
          await client.navigate(targetUrl);
        }
        await client.focus();
        return;
      } catch {
        await clientsApi.openWindow?.(targetUrl);
        return;
      }
    }

    await clientsApi.openWindow?.(targetUrl);
  }

  return {
    cacheName,
    handleInstall,
    handleActivate,
    resolveFetch,
    handleMessage,
    handlePush,
    handleNotificationClick,
  };
}
