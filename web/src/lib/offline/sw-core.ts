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

export interface SwClientsLike {
  claim(): Promise<void>;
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

  return {
    cacheName,
    handleInstall,
    handleActivate,
    resolveFetch,
    handleMessage,
  };
}
