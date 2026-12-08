export interface CacheEntry<T = unknown> {
  key: string;
  data: T;
  cachedAt: number;
}

export type OutboxMethod = "POST" | "PUT" | "PATCH" | "DELETE";
export type OutboxItemStatus = "pending" | "syncing" | "conflict" | "failed";

export interface OutboxItem {
  id: string;
  seq: number;
  lane: string;
  method: OutboxMethod;
  path: string;
  body?: unknown;
  label: string;
  idempotencyKey: string;
  status: OutboxItemStatus;
  attempts: number;
  error?: string;
  httpStatus?: number;
  indeterminate?: boolean;
  syncLeaseUntil?: number;
  nextRetryAt?: number;
  createdAt: number;
  updatedAt: number;
}

export interface OfflineStorage {
  readonly userId: string;
  readonly degraded: boolean;
  getCache<T>(key: string): Promise<CacheEntry<T> | null>;
  putCache<T>(entry: CacheEntry<T>): Promise<void>;
  deleteCache(key: string): Promise<void>;
  clearCache(): Promise<void>;
  listOutbox(): Promise<OutboxItem[]>;
  appendOutbox(item: Omit<OutboxItem, "seq">): Promise<OutboxItem>;
  putOutbox(item: OutboxItem): Promise<void>;
  updateOutboxIf(
    id: string,
    predicate: (current: OutboxItem) => boolean,
    updater: (current: OutboxItem) => OutboxItem,
  ): Promise<OutboxItem | null>;
  deleteOutbox(id: string): Promise<void>;
  deleteOutboxIf(
    id: string,
    predicate: (current: OutboxItem) => boolean,
  ): Promise<boolean>;
  clearOutbox(): Promise<void>;
  close(): void;
}

const DB_PREFIX = "home-app-offline-";
const DB_VERSION = 1;
const STORE_CACHE = "read_cache";
const STORE_OUTBOX = "outbox";
const IDB_OPEN_TIMEOUT_MS = 2500;

/**
 * Strips reactive proxies (e.g. Svelte `$state` proxies) and preserves verbatim strings
 * like PostgreSQL microsecond timestamps before persisting to IndexedDB.
 */
export function cloneSerializable<T>(value: T): T {
  if (value === undefined) return value;
  return JSON.parse(JSON.stringify(value)) as T;
}

/**
 * Generates a UUIDv4 idempotency key that works on both secure origins and
 * plain-HTTP local LAN origins (where `crypto.randomUUID` is unavailable).
 */
export function generateIdempotencyKey(): string {
  if (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function") {
    return crypto.randomUUID();
  }
  const bytes = new Uint8Array(16);
  if (typeof crypto !== "undefined" && typeof crypto.getRandomValues === "function") {
    crypto.getRandomValues(bytes);
  } else {
    for (let i = 0; i < bytes.length; i += 1) {
      bytes[i] = Math.floor(Math.random() * 256);
    }
  }
  bytes[6] = (bytes[6] & 0x0f) | 0x40;
  bytes[8] = (bytes[8] & 0x3f) | 0x80;
  const hex = Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

interface MemoryBucket {
  cache: Map<string, CacheEntry>;
  outbox: Map<string, OutboxItem>;
}

const memoryBuckets = new Map<string, MemoryBucket>();

function getMemoryBucket(userId: string): MemoryBucket {
  let bucket = memoryBuckets.get(userId);
  if (!bucket) {
    bucket = { cache: new Map(), outbox: new Map() };
    memoryBuckets.set(userId, bucket);
  }
  return bucket;
}

export function resetMemoryOfflineStorage(): void {
  memoryBuckets.clear();
}

export function getMemoryOutboxCount(): number {
  let count = 0;
  for (const bucket of memoryBuckets.values()) {
    count += bucket.outbox.size;
  }
  return count;
}

export class MemoryOfflineStorage implements OfflineStorage {
  readonly userId: string;
  readonly degraded: boolean;

  constructor(userId: string, degraded = true) {
    this.userId = userId;
    this.degraded = degraded;
  }

  async getCache<T>(key: string): Promise<CacheEntry<T> | null> {
    const entry = getMemoryBucket(this.userId).cache.get(key);
    return entry ? (cloneSerializable(entry) as CacheEntry<T>) : null;
  }

  async putCache<T>(entry: CacheEntry<T>): Promise<void> {
    getMemoryBucket(this.userId).cache.set(entry.key, cloneSerializable(entry));
  }

  async deleteCache(key: string): Promise<void> {
    getMemoryBucket(this.userId).cache.delete(key);
  }

  async clearCache(): Promise<void> {
    getMemoryBucket(this.userId).cache.clear();
  }

  async listOutbox(): Promise<OutboxItem[]> {
    const items = Array.from(getMemoryBucket(this.userId).outbox.values()).map((item) =>
      cloneSerializable(item),
    );
    items.sort((a, b) => a.seq - b.seq || a.createdAt - b.createdAt);
    return items;
  }

  async appendOutbox(item: Omit<OutboxItem, "seq">): Promise<OutboxItem> {
    const bucket = getMemoryBucket(this.userId).outbox;
    let maxSeq = 0;
    for (const existing of bucket.values()) {
      if (existing.seq > maxSeq) maxSeq = existing.seq;
    }
    const assigned = cloneSerializable({ ...item, seq: maxSeq + 1 });
    bucket.set(assigned.id, assigned);
    return cloneSerializable(assigned);
  }

  async putOutbox(item: OutboxItem): Promise<void> {
    getMemoryBucket(this.userId).outbox.set(item.id, cloneSerializable(item));
  }

  async updateOutboxIf(
    id: string,
    predicate: (current: OutboxItem) => boolean,
    updater: (current: OutboxItem) => OutboxItem,
  ): Promise<OutboxItem | null> {
    const bucket = getMemoryBucket(this.userId).outbox;
    const current = bucket.get(id);
    if (!current || !predicate(current)) return null;
    const next = cloneSerializable(updater(cloneSerializable(current)));
    bucket.set(id, next);
    return cloneSerializable(next);
  }

  async deleteOutbox(id: string): Promise<void> {
    getMemoryBucket(this.userId).outbox.delete(id);
  }

  async deleteOutboxIf(
    id: string,
    predicate: (current: OutboxItem) => boolean,
  ): Promise<boolean> {
    const bucket = getMemoryBucket(this.userId).outbox;
    const current = bucket.get(id);
    if (!current || !predicate(current)) return false;
    bucket.delete(id);
    return true;
  }

  async clearOutbox(): Promise<void> {
    getMemoryBucket(this.userId).outbox.clear();
  }

  close(): void {
    // In-memory buckets persist across reconnects until explicitly cleared.
  }
}

function isQuotaError(err: unknown): boolean {
  return (
    err instanceof DOMException &&
    (err.name === "QuotaExceededError" || err.name === "NS_ERROR_DOM_QUOTA_REACHED")
  );
}

function runTx<T>(
  db: IDBDatabase,
  storeName: string,
  mode: IDBTransactionMode,
  op: (store: IDBObjectStore) => IDBRequest<T>,
): Promise<T> {
  return new Promise((resolve, reject) => {
    const tx = db.transaction(storeName, mode);
    const store = tx.objectStore(storeName);
    const req = op(store);
    let result: T;
    req.onsuccess = () => {
      result = req.result;
    };
    req.onerror = () => reject(req.error ?? new Error("IndexedDB request failed"));
    tx.oncomplete = () => resolve(result);
    tx.onerror = () => reject(tx.error ?? new Error("IndexedDB transaction failed"));
    tx.onabort = () => reject(tx.error ?? new Error("IndexedDB transaction aborted"));
  });
}

function openIdb(userId: string): Promise<IDBDatabase> {
  return new Promise((resolve, reject) => {
    if (typeof indexedDB === "undefined") {
      reject(new Error("IndexedDB unavailable"));
      return;
    }

    let settled = false;
    const timer = setTimeout(() => {
      if (!settled) {
        settled = true;
        reject(new Error("IndexedDB open timed out"));
      }
    }, IDB_OPEN_TIMEOUT_MS);

    let req: IDBOpenDBRequest;
    try {
      req = indexedDB.open(`${DB_PREFIX}${userId}`, DB_VERSION);
    } catch (err) {
      clearTimeout(timer);
      reject(err);
      return;
    }

    req.onupgradeneeded = () => {
      const db = req.result;
      if (!db.objectStoreNames.contains(STORE_CACHE)) {
        db.createObjectStore(STORE_CACHE, { keyPath: "key" });
      }
      if (!db.objectStoreNames.contains(STORE_OUTBOX)) {
        db.createObjectStore(STORE_OUTBOX, { keyPath: "id" });
      }
    };

    req.onsuccess = () => {
      clearTimeout(timer);
      const db = req.result;
      if (settled) {
        db.close();
        return;
      }
      settled = true;
      db.onversionchange = () => {
        db.close();
      };
      resolve(db);
    };

    req.onerror = () => {
      clearTimeout(timer);
      if (!settled) {
        settled = true;
        reject(req.error ?? new Error("IndexedDB open failed"));
      }
    };

    req.onblocked = () => {
      // Wait for timeout if another tab holds an older version.
    };
  });
}

class IdbOfflineStorage implements OfflineStorage {
  readonly userId: string;
  readonly degraded = false;
  private db: IDBDatabase | null;
  private closed = false;

  constructor(userId: string, db: IDBDatabase) {
    this.userId = userId;
    this.db = db;
  }

  private async ensureDb(): Promise<IDBDatabase> {
    if (this.closed) {
      throw new Error("Offline storage has been closed");
    }
    if (this.db) return this.db;
    this.db = await openIdb(this.userId);
    if (this.closed) {
      this.db.close();
      this.db = null;
      throw new Error("Offline storage has been closed");
    }
    return this.db;
  }

  async getCache<T>(key: string): Promise<CacheEntry<T> | null> {
    const db = await this.ensureDb();
    const row = await runTx<CacheEntry<T> | undefined>(db, STORE_CACHE, "readonly", (s) =>
      s.get(key),
    );
    return row ?? null;
  }

  async putCache<T>(entry: CacheEntry<T>): Promise<void> {
    const clean = cloneSerializable(entry);
    const db = await this.ensureDb();
    try {
      await runTx(db, STORE_CACHE, "readwrite", (s) => s.put(clean));
    } catch (err) {
      if (!isQuotaError(err)) throw err;
      // Only evict read cache on quota pressure; never drop queued mutations.
      await runTx(db, STORE_CACHE, "readwrite", (s) => s.clear());
      await runTx(db, STORE_CACHE, "readwrite", (s) => s.put(clean));
    }
  }

  async deleteCache(key: string): Promise<void> {
    const db = await this.ensureDb();
    await runTx(db, STORE_CACHE, "readwrite", (s) => s.delete(key));
  }

  async clearCache(): Promise<void> {
    const db = await this.ensureDb();
    await runTx(db, STORE_CACHE, "readwrite", (s) => s.clear());
  }

  async listOutbox(): Promise<OutboxItem[]> {
    const db = await this.ensureDb();
    const items = await runTx<OutboxItem[]>(db, STORE_OUTBOX, "readonly", (s) => s.getAll());
    items.sort((a, b) => a.seq - b.seq || a.createdAt - b.createdAt);
    return items;
  }

  async appendOutbox(item: Omit<OutboxItem, "seq">): Promise<OutboxItem> {
    const db = await this.ensureDb();
    return new Promise((resolve, reject) => {
      const tx = db.transaction(STORE_OUTBOX, "readwrite");
      const store = tx.objectStore(STORE_OUTBOX);
      const listReq = store.getAll();
      let assigned: OutboxItem;
      listReq.onsuccess = () => {
        const existing = (listReq.result as OutboxItem[]) ?? [];
        let maxSeq = 0;
        for (const row of existing) {
          if (row.seq > maxSeq) maxSeq = row.seq;
        }
        assigned = cloneSerializable({ ...item, seq: maxSeq + 1 });
        store.put(assigned);
      };
      listReq.onerror = () =>
        reject(listReq.error ?? new Error("IndexedDB outbox read failed"));
      tx.oncomplete = () => resolve(cloneSerializable(assigned));
      tx.onerror = () => reject(tx.error ?? new Error("IndexedDB transaction failed"));
      tx.onabort = () => reject(tx.error ?? new Error("IndexedDB transaction aborted"));
    });
  }

  async putOutbox(item: OutboxItem): Promise<void> {
    const clean = cloneSerializable(item);
    const db = await this.ensureDb();
    await runTx(db, STORE_OUTBOX, "readwrite", (s) => s.put(clean));
  }

  async updateOutboxIf(
    id: string,
    predicate: (current: OutboxItem) => boolean,
    updater: (current: OutboxItem) => OutboxItem,
  ): Promise<OutboxItem | null> {
    const db = await this.ensureDb();
    return new Promise((resolve, reject) => {
      const tx = db.transaction(STORE_OUTBOX, "readwrite");
      const store = tx.objectStore(STORE_OUTBOX);
      const getReq = store.get(id);
      let updated: OutboxItem | null = null;
      getReq.onsuccess = () => {
        const current = getReq.result as OutboxItem | undefined;
        if (current && predicate(current)) {
          updated = cloneSerializable(updater(cloneSerializable(current)));
          store.put(updated);
        }
      };
      getReq.onerror = () =>
        reject(getReq.error ?? new Error("IndexedDB outbox read failed"));
      tx.oncomplete = () => resolve(updated ? cloneSerializable(updated) : null);
      tx.onerror = () => reject(tx.error ?? new Error("IndexedDB transaction failed"));
      tx.onabort = () => reject(tx.error ?? new Error("IndexedDB transaction aborted"));
    });
  }

  async deleteOutbox(id: string): Promise<void> {
    const db = await this.ensureDb();
    await runTx(db, STORE_OUTBOX, "readwrite", (s) => s.delete(id));
  }

  async deleteOutboxIf(
    id: string,
    predicate: (current: OutboxItem) => boolean,
  ): Promise<boolean> {
    const db = await this.ensureDb();
    return new Promise((resolve, reject) => {
      const tx = db.transaction(STORE_OUTBOX, "readwrite");
      const store = tx.objectStore(STORE_OUTBOX);
      const getReq = store.get(id);
      let deleted = false;
      getReq.onsuccess = () => {
        const current = getReq.result as OutboxItem | undefined;
        if (current && predicate(current)) {
          store.delete(id);
          deleted = true;
        }
      };
      getReq.onerror = () =>
        reject(getReq.error ?? new Error("IndexedDB outbox read failed"));
      tx.oncomplete = () => resolve(deleted);
      tx.onerror = () => reject(tx.error ?? new Error("IndexedDB transaction failed"));
      tx.onabort = () => reject(tx.error ?? new Error("IndexedDB transaction aborted"));
    });
  }

  async clearOutbox(): Promise<void> {
    const db = await this.ensureDb();
    await runTx(db, STORE_OUTBOX, "readwrite", (s) => s.clear());
  }

  close(): void {
    this.closed = true;
    this.db?.close();
    this.db = null;
  }
}

export async function openOfflineStorage(userId: string): Promise<OfflineStorage> {
  if ((memoryBuckets.get(userId)?.outbox.size ?? 0) > 0) {
    return new MemoryOfflineStorage(userId, true);
  }
  if (typeof indexedDB === "undefined") {
    return new MemoryOfflineStorage(userId, true);
  }
  try {
    const db = await openIdb(userId);
    return new IdbOfflineStorage(userId, db);
  } catch {
    return new MemoryOfflineStorage(userId, true);
  }
}

export async function clearUserReadCache(userId: string): Promise<void> {
  memoryBuckets.get(userId)?.cache.clear();
  if (typeof indexedDB === "undefined") return;
  try {
    const db = await openIdb(userId);
    try {
      await runTx(db, STORE_CACHE, "readwrite", (s) => s.clear());
    } finally {
      db.close();
    }
  } catch {
    // Ignore when database does not exist or IDB is unavailable.
  }
}

const DELETE_DB_TIMEOUT_MS = 3_000;

export async function deleteUserOfflineDatabase(
  userId: string,
  timeoutMs = DELETE_DB_TIMEOUT_MS,
): Promise<void> {
  memoryBuckets.delete(userId);
  if (typeof indexedDB === "undefined") return;
  await new Promise<void>((resolve) => {
    let settled = false;
    const finish = () => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      resolve();
    };
    const timer = setTimeout(finish, timeoutMs);
    try {
      const req = indexedDB.deleteDatabase(`${DB_PREFIX}${userId}`);
      req.onsuccess = finish;
      req.onerror = finish;
      req.onblocked = finish;
    } catch {
      finish();
    }
  });
}
