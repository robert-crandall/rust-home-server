/**
 * Minimal in-memory IDBFactory shim for Vitest jsdom so tests exercise the real
 * IdbOfflineStorage, openIdb, quota-eviction, and deleteDatabase paths.
 */

type StoreMap = Map<string, unknown>;
type DbStores = Map<string, StoreMap>;

const databases = new Map<string, DbStores>();
let failNextCachePutWithQuota = false;

export function resetFakeIndexedDb(): void {
  databases.clear();
  failNextCachePutWithQuota = false;
}

export function injectNextCacheQuotaError(): void {
  failNextCachePutWithQuota = true;
}

function makeRequest<T>(executor: (req: IDBRequest<T>) => void): IDBRequest<T> {
  const req = {
    result: undefined as unknown as T,
    error: null as DOMException | null,
    onsuccess: null as ((this: IDBRequest<T>, ev: Event) => unknown) | null,
    onerror: null as ((this: IDBRequest<T>, ev: Event) => unknown) | null,
  } as unknown as IDBRequest<T>;
  queueMicrotask(() => executor(req));
  return req;
}

function makeFakeDb(name: string, stores: DbStores): IDBDatabase {
  const db = {
    name,
    version: 1,
    onversionchange: null as ((this: IDBDatabase, ev: IDBVersionChangeEvent) => unknown) | null,
    objectStoreNames: {
      contains: (storeName: string) => stores.has(storeName),
    } as DOMStringList,
    createObjectStore(storeName: string) {
      if (!stores.has(storeName)) stores.set(storeName, new Map());
      return {} as IDBObjectStore;
    },
    close() {},
    transaction(storeName: string) {
      const storeMap = stores.get(storeName);
      if (!storeMap) throw new DOMException(`Missing store ${storeName}`, "NotFoundError");

      const tx = {
        error: null as DOMException | null,
        oncomplete: null as ((this: IDBTransaction, ev: Event) => unknown) | null,
        onerror: null as ((this: IDBTransaction, ev: Event) => unknown) | null,
        onabort: null as ((this: IDBTransaction, ev: Event) => unknown) | null,
        objectStore() {
          let pending = 0;
          let failed = false;

          const finishOne = () => {
            pending -= 1;
            if (pending === 0 && !failed) {
              queueMicrotask(() => tx.oncomplete?.call(tx as unknown as IDBTransaction, new Event("complete")));
            }
          };

          const runOp = <T>(fn: () => T) => {
            pending += 1;
            return makeRequest<T>((req) => {
              try {
                const value = fn();
                (req as { result: T }).result = value;
                req.onsuccess?.call(req, new Event("success"));
                finishOne();
              } catch (err) {
                failed = true;
                const domErr =
                  err instanceof DOMException
                    ? err
                    : new DOMException(String(err), "UnknownError");
                (req as { error: DOMException }).error = domErr;
                tx.error = domErr;
                req.onerror?.call(req, new Event("error"));
                tx.onerror?.call(tx as unknown as IDBTransaction, new Event("error"));
              }
            });
          };

          return {
            get: (key: string) => runOp(() => storeMap.get(key)),
            getAll: () => runOp(() => Array.from(storeMap.values())),
            put: (value: { key?: string; id?: string }) =>
              runOp(() => {
                if (storeName === "read_cache" && failNextCachePutWithQuota) {
                  failNextCachePutWithQuota = false;
                  throw new DOMException("Quota exceeded", "QuotaExceededError");
                }
                const k = value.key ?? value.id;
                if (typeof k !== "string") throw new Error("Missing key");
                storeMap.set(k, structuredClone(value));
                return k;
              }),
            delete: (key: string) =>
              runOp(() => {
                storeMap.delete(key);
                return undefined;
              }),
            clear: () =>
              runOp(() => {
                storeMap.clear();
                return undefined;
              }),
          } as unknown as IDBObjectStore;
        },
      };
      return tx as unknown as IDBTransaction;
    },
  };
  return db as unknown as IDBDatabase;
}

export function installFakeIndexedDb(): void {
  const factory = {
    open(name: string) {
      const req = {
        result: undefined as unknown as IDBDatabase,
        error: null as DOMException | null,
        onupgradeneeded: null as ((this: IDBOpenDBRequest, ev: IDBVersionChangeEvent) => unknown) | null,
        onsuccess: null as ((this: IDBOpenDBRequest, ev: Event) => unknown) | null,
        onerror: null as ((this: IDBOpenDBRequest, ev: Event) => unknown) | null,
        onblocked: null as ((this: IDBOpenDBRequest, ev: Event) => unknown) | null,
      } as unknown as IDBOpenDBRequest;

      queueMicrotask(() => {
        let stores = databases.get(name);
        const needsUpgrade = !stores;
        if (!stores) {
          stores = new Map();
          databases.set(name, stores);
        }
        const db = makeFakeDb(name, stores);
        (req as { result: IDBDatabase }).result = db;
        if (needsUpgrade) {
          req.onupgradeneeded?.call(req, new Event("upgradeneeded") as IDBVersionChangeEvent);
        }
        req.onsuccess?.call(req, new Event("success"));
      });
      return req;
    },
    deleteDatabase(name: string) {
      const req = {
        result: undefined,
        error: null,
        onsuccess: null as ((this: IDBOpenDBRequest, ev: Event) => unknown) | null,
        onerror: null as ((this: IDBOpenDBRequest, ev: Event) => unknown) | null,
        onblocked: null as ((this: IDBOpenDBRequest, ev: Event) => unknown) | null,
      } as unknown as IDBOpenDBRequest;
      queueMicrotask(() => {
        databases.delete(name);
        req.onsuccess?.call(req, new Event("success"));
      });
      return req;
    },
  } as unknown as IDBFactory;

  Object.defineProperty(globalThis, "indexedDB", {
    configurable: true,
    writable: true,
    value: factory,
  });
}
