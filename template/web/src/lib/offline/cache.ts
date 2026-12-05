import type { CacheEntry, OfflineStorage } from "./storage";

export type QueryParamValue = string | number | boolean | null | undefined;

/**
 * Normalizes a request path and optional query parameters into a stable cache key
 * so parameterized views (e.g. `?days=90&repo=foo`) cache deterministically.
 */
export function buildCacheKey(
  path: string,
  query?: Record<string, QueryParamValue>,
): string {
  if (!query) return path;
  const entries = Object.entries(query)
    .filter(([, value]) => value !== undefined && value !== null && value !== "")
    .sort(([a], [b]) => a.localeCompare(b));
  if (entries.length === 0) return path;
  const params = new URLSearchParams();
  for (const [key, value] of entries) {
    params.set(key, String(value));
  }
  return `${path}?${params.toString()}`;
}

export interface CacheMeta {
  fromCache: boolean;
  cachedAt: number;
}

export interface SwrResult<T> {
  data: T | null;
  fromCache: boolean;
  cachedAt: number | null;
  offline: boolean;
  error?: string;
}

export class OfflineReadCache {
  private storage: OfflineStorage;
  private getMutationSeq: () => number;
  private requestSeqByKey = new Map<string, number>();
  private disposed = false;

  constructor(storage: OfflineStorage, getMutationSeq: () => number = () => 0) {
    this.storage = storage;
    this.getMutationSeq = getMutationSeq;
  }

  dispose(): void {
    this.disposed = true;
    this.requestSeqByKey.clear();
  }

  async get<T>(key: string): Promise<CacheEntry<T> | null> {
    if (this.disposed) return null;
    try {
      return await this.storage.getCache<T>(key);
    } catch {
      return null;
    }
  }

  async set<T>(key: string, data: T): Promise<CacheEntry<T>> {
    const entry: CacheEntry<T> = {
      key,
      data,
      cachedAt: Date.now(),
    };
    if (this.disposed) return entry;
    try {
      await this.storage.putCache(entry);
    } catch {
      // Cache persistence is best-effort; callers still receive fresh data.
    }
    return entry;
  }

  async remove(key: string): Promise<void> {
    try {
      await this.storage.deleteCache(key);
    } catch {
      // Ignore storage errors on cache eviction.
    }
  }

  async clear(): Promise<void> {
    for (const [key, seq] of this.requestSeqByKey) {
      this.requestSeqByKey.set(key, seq + 1);
    }
    try {
      await this.storage.clearCache();
    } catch {
      // Ignore storage errors on cache clear.
    }
  }

  /**
   * Stale-while-revalidate helper:
   * 1. Emits cached data immediately if present.
   * 2. Runs `load()` in parallel and updates cache + UI unless a newer request or
   *    local mutation started after `load()` began (preventing stale GETs from
   *    clobbering optimistic state).
   * 3. On offline/network failure, keeps cached data intact and returns `offline: true`.
   */
  async swr<T>(
    key: string,
    load: () => Promise<{ data?: T; offline?: boolean; error?: string }>,
    onData: (data: T, meta: CacheMeta) => void,
    options?: { allowOverwriteAfterMutation?: boolean },
  ): Promise<SwrResult<T>> {
    const reqSeq = (this.requestSeqByKey.get(key) ?? 0) + 1;
    this.requestSeqByKey.set(key, reqSeq);
    const startMutationSeq = this.getMutationSeq();

    let deliveredFresh = false;
    let cachedEntry: CacheEntry<T> | null = null;

    const cachePromise = this.get<T>(key).then((entry) => {
      cachedEntry = entry;
      if (
        !this.disposed &&
        entry &&
        !deliveredFresh &&
        this.requestSeqByKey.get(key) === reqSeq &&
        (options?.allowOverwriteAfterMutation || this.getMutationSeq() === startMutationSeq)
      ) {
        onData(entry.data, { fromCache: true, cachedAt: entry.cachedAt });
      }
      return entry;
    });

    let freshResult: { data?: T; offline?: boolean; error?: string };
    try {
      freshResult = await load();
    } catch {
      await cachePromise;
      return {
        data: cachedEntry ? (cachedEntry as CacheEntry<T>).data : null,
        fromCache: cachedEntry !== null,
        cachedAt: cachedEntry ? (cachedEntry as CacheEntry<T>).cachedAt : null,
        offline: true,
      };
    }

    await cachePromise;

    const stillFresh = () =>
      !this.disposed &&
      this.requestSeqByKey.get(key) === reqSeq &&
      (options?.allowOverwriteAfterMutation || this.getMutationSeq() === startMutationSeq);

    if (freshResult.data !== undefined && !freshResult.error) {
      deliveredFresh = true;
      if (stillFresh()) {
        const saved = await this.set(key, freshResult.data);
        if (stillFresh()) {
          onData(saved.data, { fromCache: false, cachedAt: saved.cachedAt });
        }
        return {
          data: saved.data,
          fromCache: false,
          cachedAt: saved.cachedAt,
          offline: false,
        };
      }
      return {
        data: freshResult.data,
        fromCache: false,
        cachedAt: Date.now(),
        offline: false,
      };
    }

    return {
      data: cachedEntry ? (cachedEntry as CacheEntry<T>).data : null,
      fromCache: cachedEntry !== null,
      cachedAt: cachedEntry ? (cachedEntry as CacheEntry<T>).cachedAt : null,
      offline: Boolean(freshResult.offline),
      error: freshResult.error,
    };
  }
}
