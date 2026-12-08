import {
  api,
  type PushSubscriptionItem,
  type PushTestResponse,
  type SubscribePushRequest,
} from "./api/client";
import { registerAppServiceWorker } from "./offline/sw-register";

export const PUSH_CLEANUP_TIMEOUT_MS = 3000;
export const SW_READY_TIMEOUT_MS = 10_000;
export const SW_POLL_INTERVAL_MS = 250;

export interface DevicePushSubscription {
  endpoint: string;
  keys: { p256dh: string; auth: string } | null;
  applicationServerKey: ArrayBuffer | null;
  unsubscribe: () => Promise<boolean>;
}

export interface PushCapability {
  supported: boolean;
  permission: NotificationPermission | "unsupported";
  requiresHomeScreenInstall: boolean;
}

export type RemoveServerPushResult = "removed" | "user_mismatch" | "failed";

export interface PostSubscribeResult {
  ok: boolean;
  error?: string;
  endpointForeign?: boolean;
  endpointRevoked?: boolean;
  userMismatch?: boolean;
}

export interface PushLifecycleDeps {
  isSupported?: () => boolean;
  getPermission?: () => NotificationPermission;
  requestPermission?: () => Promise<NotificationPermission>;
  getRegistration?: () => Promise<PushRegistrationLike | null>;
  getVapidKey?: () => Promise<{
    enabled: boolean;
    publicKey: string | null;
    error?: string;
  }>;
  listSubscriptions?: () => Promise<{
    subscriptions?: PushSubscriptionItem[];
    error?: string;
  }>;
  postSubscribe?: (
    body: SubscribePushRequest,
    expectedUserId?: string,
  ) => Promise<PostSubscribeResult>;
  expectedUserId?: string;
  /** Returns true if the initiating session signed out or switched users while the operation was in flight. */
  isStale?: () => boolean;
  /** Returns true if another authenticated session is currently active (not signing out) so stale rollback checks ownership before unsubscribing. */
  isActiveSession?: () => boolean;
  /** Pre-warmed VAPID public key so one-tap WebKit subscribe needs no preceding network await. */
  vapidPublicKey?: string | null;
  /** Pre-warmed active ServiceWorkerRegistration so PushManager.subscribe() runs synchronously inside transient user activation. */
  activeRegistration?: PushRegistrationLike | null;
  postUnsubscribe?: (
    endpoint: string,
    expectedUserId?: string,
  ) => Promise<boolean | RemoveServerPushResult>;
  postTest?: () => Promise<{
    ok: boolean;
    result?: PushTestResponse;
    error?: string;
  }>;
  timeoutMs?: number;
}

export interface ActiveRegistrationDeps {
  getRegistration: () => Promise<ServiceWorkerRegistration | undefined>;
  ready: () => Promise<ServiceWorkerRegistration>;
  /** Optional recovery hook invoked once when no worker is active, installing, or waiting. */
  register?: () => Promise<ServiceWorkerRegistration | undefined>;
  timeoutMs?: number;
  pollIntervalMs?: number;
}

export interface PushRegistrationLike {
  active?: ServiceWorker | null;
  pushManager: {
    getSubscription(): Promise<BrowserPushSubscriptionLike | null>;
    subscribe(options: {
      userVisibleOnly: boolean;
      applicationServerKey: Uint8Array<ArrayBuffer>;
    }): Promise<BrowserPushSubscriptionLike>;
  };
}

export interface BrowserPushSubscriptionLike {
  endpoint: string;
  options?: { applicationServerKey?: ArrayBuffer | null };
  toJSON(): { endpoint?: string; keys?: { p256dh?: string; auth?: string } };
  unsubscribe(): Promise<boolean>;
}

export type InvalidateResult = "invalidated" | "absent" | "failed";

export interface SubscribePushResult {
  ok: boolean;
  endpoint?: string;
  permission?: NotificationPermission | "unsupported";
  error?: string;
}

export interface UnsubscribePushResult {
  ok: boolean;
  error?: string;
}

export interface TestPushResult {
  ok: boolean;
  sent?: number;
  failed?: number;
  removed?: number;
  error?: string;
}

export function isPushSupported(): boolean {
  return (
    typeof window !== "undefined" &&
    typeof navigator !== "undefined" &&
    "serviceWorker" in navigator &&
    "PushManager" in window &&
    "Notification" in window
  );
}

export function isStandalonePwa(): boolean {
  if (typeof window === "undefined") return false;
  const standaloneMedia =
    typeof window.matchMedia === "function" &&
    window.matchMedia("(display-mode: standalone)").matches;
  const iosStandalone =
    typeof navigator !== "undefined" &&
    (navigator as Navigator & { standalone?: boolean }).standalone === true;
  return standaloneMedia || iosStandalone;
}

export function isIosBrowser(): boolean {
  if (typeof navigator === "undefined") return false;
  const ua = navigator.userAgent ?? "";
  if (/iPhone|iPad|iPod/i.test(ua)) return true;
  return /Macintosh/i.test(ua) && navigator.maxTouchPoints > 1;
}

export function getNotificationPermission(): NotificationPermission | "unsupported" {
  if (!isPushSupported()) return "unsupported";
  return Notification.permission;
}

export function getPushCapability(): PushCapability {
  const supported = isPushSupported();
  return {
    supported,
    permission: supported ? Notification.permission : "unsupported",
    requiresHomeScreenInstall: isIosBrowser() && !isStandalonePwa(),
  };
}

export function urlBase64ToUint8Array(base64Url: string): Uint8Array<ArrayBuffer> {
  const trimmed = base64Url.trim();
  const padding = "=".repeat((4 - (trimmed.length % 4)) % 4);
  const base64 = (trimmed + padding).replace(/-/g, "+").replace(/_/g, "/");
  const raw = atob(base64);
  const buffer = new ArrayBuffer(raw.length);
  const output = new Uint8Array(buffer);
  for (let i = 0; i < raw.length; i += 1) {
    output[i] = raw.charCodeAt(i);
  }
  return output;
}

function arrayBuffersEqual(
  left: ArrayBuffer | null | undefined,
  right: Uint8Array,
): boolean {
  if (!left || left.byteLength !== right.byteLength) return false;
  const view = new Uint8Array(left);
  for (let i = 0; i < view.length; i += 1) {
    if (view[i] !== right[i]) return false;
  }
  return true;
}

function toDeviceSubscription(
  sub: BrowserPushSubscriptionLike,
): DevicePushSubscription {
  const json = sub.toJSON();
  const p256dh = json.keys?.p256dh ?? "";
  const auth = json.keys?.auth ?? "";
  return {
    endpoint: sub.endpoint,
    keys: p256dh && auth ? { p256dh, auth } : null,
    applicationServerKey: sub.options?.applicationServerKey ?? null,
    unsubscribe: () => sub.unsubscribe(),
  };
}

function withTimeout<T>(promise: Promise<T>, timeoutMs: number): Promise<T> {
  if (timeoutMs <= 0) return promise;
  return new Promise<T>((resolve, reject) => {
    const timer = setTimeout(() => {
      reject(new Error("push operation timed out"));
    }, timeoutMs);
    promise.then(
      (value) => {
        clearTimeout(timer);
        resolve(value);
      },
      (err) => {
        clearTimeout(timer);
        reject(err);
      },
    );
  });
}

function delay(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

/**
 * Waits for a Service Worker registration with an active worker, bounded by a
 * deadline so a stalled `navigator.serviceWorker.ready` (an iOS quirk) never
 * hangs forever. When no worker is active, installing, or waiting, invokes the
 * optional `register` recovery hook once before polling.
 */
export async function waitForActiveRegistration(
  deps: ActiveRegistrationDeps,
): Promise<ServiceWorkerRegistration> {
  const timeoutMs = deps.timeoutMs ?? SW_READY_TIMEOUT_MS;
  const pollIntervalMs = deps.pollIntervalMs ?? SW_POLL_INTERVAL_MS;
  const deadline = Date.now() + timeoutMs;

  const getBoundedRegistration = async (): Promise<
    ServiceWorkerRegistration | undefined
  > => {
    const remaining = deadline - Date.now();
    if (remaining <= 0) return undefined;
    return withTimeout(deps.getRegistration(), remaining).catch(() => undefined);
  };

  const first = await getBoundedRegistration();
  if (first?.active) return first;
  if (deadline - Date.now() <= 0) {
    throw new Error("Service Worker did not become active in time");
  }

  let readyReg: ServiceWorkerRegistration | undefined;
  let recoveryAttempted = false;
  const maybeRecover = (reg: ServiceWorkerRegistration | undefined) => {
    if (
      recoveryAttempted ||
      !deps.register ||
      (reg && (reg.installing || reg.waiting))
    ) {
      return;
    }
    recoveryAttempted = true;
    void deps.register().then(
      (recovered) => {
        if (recovered?.active) readyReg = recovered;
      },
      () => {},
    );
  };
  maybeRecover(first);
  void deps.ready().then(
    (reg) => {
      if (reg?.active) readyReg = reg;
    },
    () => {},
  );

  for (;;) {
    if (readyReg) return readyReg;
    const remaining = deadline - Date.now();
    if (remaining <= 0) {
      throw new Error("Service Worker did not become active in time");
    }
    await delay(Math.min(pollIntervalMs, remaining));
    if (readyReg) return readyReg;
    const reg = await getBoundedRegistration();
    if (reg?.active) return reg;
    if (deadline - Date.now() > 0) {
      maybeRecover(reg);
    }
  }
}

export function waitForAppServiceWorker(): Promise<ServiceWorkerRegistration> {
  return waitForActiveRegistration({
    getRegistration: () => navigator.serviceWorker.getRegistration(),
    ready: () => navigator.serviceWorker.ready,
    register: () => registerAppServiceWorker(),
  });
}

async function defaultGetRegistration(): Promise<PushRegistrationLike | null> {
  if (
    typeof navigator === "undefined" ||
    !("serviceWorker" in navigator) ||
    typeof window === "undefined" ||
    !("PushManager" in window)
  ) {
    return null;
  }
  // Use getRegistration() instead of navigator.serviceWorker.ready so read/cleanup
  // calls never hang indefinitely when no Service Worker is registered.
  const reg = await navigator.serviceWorker.getRegistration();
  if (!reg || !reg.pushManager) return null;
  return reg as unknown as PushRegistrationLike;
}

async function defaultGetActiveRegistration(): Promise<PushRegistrationLike | null> {
  if (
    typeof navigator === "undefined" ||
    !("serviceWorker" in navigator) ||
    typeof window === "undefined" ||
    !("PushManager" in window)
  ) {
    return null;
  }
  try {
    const reg = await waitForAppServiceWorker();
    if (!reg.pushManager) return null;
    return reg as unknown as PushRegistrationLike;
  } catch {
    return null;
  }
}

export async function getVapidPublicKey(): Promise<{
  enabled: boolean;
  publicKey: string | null;
  error?: string;
}> {
  try {
    const { data, error, response } = await api.GET("/api/push/vapid-public-key");
    if (error || !data || !response.ok) {
      return {
        enabled: false,
        publicKey: null,
        error: error?.error ?? "Could not check push notification configuration.",
      };
    }
    return {
      enabled: data.enabled,
      publicKey: data.publicKey ?? null,
    };
  } catch {
    return {
      enabled: false,
      publicKey: null,
      error: "Could not reach the server to check push configuration.",
    };
  }
}

export async function listServerSubscriptions(): Promise<{
  subscriptions?: PushSubscriptionItem[];
  error?: string;
}> {
  try {
    const { data, error, response } = await api.GET("/api/push/subscriptions");
    if (error || !data || !response.ok) {
      return { error: error?.error ?? "Could not load push subscriptions." };
    }
    return { subscriptions: data };
  } catch {
    return { error: "Could not reach the server to load push subscriptions." };
  }
}

const PUSH_SUBSCRIBE_TIMEOUT_MS = 15_000;
const PUSH_LOCK_NAME = "home-app:push-lifecycle";
let pushMutationGen = 0;
const namedLockChains = new Map<string, Promise<void>>();

/**
 * Serializes cross-tab lifecycle mutations under a named Web Lock when
 * available, falling back to an in-tab FIFO promise chain.
 */
export async function withNamedLock<T>(
  name: string,
  fn: () => Promise<T>,
  options?: { timeoutMs?: number },
): Promise<T> {
  const webLocks =
    typeof navigator !== "undefined"
      ? (
          navigator as Navigator & {
            locks?: {
              request: <R>(
                lockName: string,
                optionsOrCallback:
                  | { signal?: AbortSignal }
                  | (() => Promise<R>),
                callback?: () => Promise<R>,
              ) => Promise<R>;
            };
          }
        ).locks
      : undefined;
  if (webLocks?.request) {
    if (options?.timeoutMs !== undefined && typeof AbortController !== "undefined") {
      const controller = new AbortController();
      let timer: ReturnType<typeof setTimeout> | undefined;
      let acquired = false;
      timer = setTimeout(() => {
        if (!acquired) {
          controller.abort();
        }
      }, options.timeoutMs);
      try {
        return await webLocks.request(name, { signal: controller.signal }, async () => {
          acquired = true;
          if (timer !== undefined) clearTimeout(timer);
          return fn();
        });
      } finally {
        if (timer !== undefined) clearTimeout(timer);
      }
    }
    return webLocks.request(name, fn);
  }
  const prev = namedLockChains.get(name) ?? Promise.resolve();
  let release!: () => void;
  const next = new Promise<void>((resolve) => {
    release = resolve;
  });
  namedLockChains.set(name, next);
  try {
    if (options?.timeoutMs !== undefined) {
      await withTimeout(prev, options.timeoutMs);
    } else {
      await prev;
    }
  } catch (err) {
    release();
    throw err;
  }
  try {
    return await fn();
  } finally {
    release();
    if (namedLockChains.get(name) === next) {
      namedLockChains.delete(name);
    }
  }
}

async function withPushLock<T>(
  fn: () => Promise<T>,
  timeoutMs?: number,
): Promise<T> {
  return withNamedLock(
    PUSH_LOCK_NAME,
    fn,
    timeoutMs !== undefined ? { timeoutMs } : undefined,
  );
}

async function defaultPostSubscribe(
  body: SubscribePushRequest,
  expectedUserId?: string,
  signal?: AbortSignal,
): Promise<PostSubscribeResult> {
  try {
    const { error, response } = await api.POST("/api/push/subscribe", {
      body,
      ...(signal ? { signal } : {}),
      ...(expectedUserId
        ? { headers: { "X-Expected-User-Id": expectedUserId } }
        : {}),
    });
    if (error || !response.ok) {
      return {
        ok: false,
        error: error?.error ?? "Could not save push subscription.",
        endpointForeign:
          response.status === 409 &&
          response.headers.get("x-push-endpoint-foreign") === "1",
        endpointRevoked:
          response.status === 410 &&
          response.headers.get("x-push-endpoint-revoked") === "1",
        userMismatch:
          response.status === 409 &&
          response.headers.get("x-user-mismatch") === "1",
      };
    }
    return { ok: true };
  } catch {
    return { ok: false, error: "Could not reach the server to save push subscription." };
  }
}

async function defaultPostTest(): Promise<{
  ok: boolean;
  result?: PushTestResponse;
  error?: string;
}> {
  try {
    const { data, error, response } = await api.POST("/api/push/test");
    if (error || !data || !response.ok) {
      return { ok: false, error: error?.error ?? "Could not send test notification." };
    }
    return { ok: true, result: data };
  } catch {
    return { ok: false, error: "Could not reach the server to send test notification." };
  }
}

function normalizeEndpoint(endpoint: string): string {
  try {
    return new URL(endpoint).href;
  } catch {
    return endpoint;
  }
}

/**
 * Checks whether this browser has an active local push subscription AND whether
 * that endpoint still has a matching server row for the current user.
 */
export async function isDeviceSubscribedOnServer(
  deps: PushLifecycleDeps = {},
): Promise<{ subscribed: boolean; endpoint: string | null; error?: string }> {
  const getReg = deps.getRegistration ?? defaultGetRegistration;
  const listSubs = deps.listSubscriptions ?? listServerSubscriptions;

  let local: DevicePushSubscription | null = null;
  try {
    const reg = await getReg();
    const rawSub = reg ? await reg.pushManager.getSubscription() : null;
    local = rawSub ? toDeviceSubscription(rawSub) : null;
  } catch {
    return {
      subscribed: false,
      endpoint: null,
      error: "Could not inspect browser push subscription.",
    };
  }
  if (!local) {
    return { subscribed: false, endpoint: null };
  }

  const expectedKey = deps.vapidPublicKey?.trim() || null;
  if (expectedKey && local.applicationServerKey) {
    try {
      const expectedBytes = urlBase64ToUint8Array(expectedKey);
      if (!arrayBuffersEqual(local.applicationServerKey, expectedBytes)) {
        return { subscribed: false, endpoint: local.endpoint };
      }
    } catch {
      return { subscribed: false, endpoint: local.endpoint };
    }
  }

  const server = await listSubs();
  if (server.error || !server.subscriptions) {
    return { subscribed: false, endpoint: local.endpoint, error: server.error };
  }
  const normalizedLocal = normalizeEndpoint(local.endpoint);
  const hasRow = server.subscriptions.some(
    (item) => normalizeEndpoint(item.endpoint) === normalizedLocal,
  );
  return { subscribed: hasRow, endpoint: local.endpoint };
}

/**
 * Subscribes this browser for Web Push in a single user gesture and saves the
 * subscription to the server.
 *
 * When `vapidPublicKey` and an active `activeRegistration` are pre-warmed and
 * permission is `"default"`, calls `PushManager.subscribe()` directly with zero
 * preceding `await`s so WebKit (iOS/iPadOS Safari PWAs) prompts for permission
 * and subscribes in a single tap. Otherwise requests permission as the first
 * `await` before resolving the VAPID key and active Service Worker.
 *
 * Rolls back a newly created browser subscription if the server save fails
 * while preserving pre-existing working subscriptions during transient failures.
 */
export async function subscribeToPush(
  deps: PushLifecycleDeps = {},
): Promise<SubscribePushResult> {
  const supported = (deps.isSupported ?? isPushSupported)();
  if (!supported) {
    return {
      ok: false,
      permission: "unsupported",
      error: "Push notifications are not supported in this browser.",
    };
  }

  const getPerm = deps.getPermission ?? (() => Notification.permission);
  const reqPerm = deps.requestPermission ?? (() => Notification.requestPermission());

  let permission = getPerm();
  if (permission === "denied") {
    return {
      ok: false,
      permission,
      error: "Notification permission is blocked in browser settings.",
    };
  }

  const warmKey = deps.vapidPublicKey?.trim() || null;
  const warmReg =
    deps.activeRegistration && deps.activeRegistration.active !== null
      ? deps.activeRegistration
      : null;

  pushMutationGen += 1;

  let rawSub: BrowserPushSubscriptionLike | null = null;
  let activeReg: PushRegistrationLike | null = warmReg;
  let applicationServerKey: Uint8Array<ArrayBuffer> | null = null;
  let createdLocally = false;

  // One-tap WebKit fast path: zero awaits before PushManager.subscribe() so
  // iOS Safari prompts for permission and creates the subscription in one tap.
  if (permission === "default" && warmKey && warmReg) {
    try {
      applicationServerKey = urlBase64ToUint8Array(warmKey);
    } catch {
      return {
        ok: false,
        permission,
        error: "Invalid VAPID public key from server.",
      };
    }
    try {
      rawSub = await warmReg.pushManager.subscribe({
        userVisibleOnly: true,
        applicationServerKey,
      });
      createdLocally = true;
      permission = "granted";
    } catch {
      const afterPerm = getPerm();
      return {
        ok: false,
        permission: afterPerm,
        error:
          afterPerm === "denied"
            ? "Notification permission is blocked in browser settings."
            : "Could not subscribe this browser to push notifications.",
      };
    }
  } else {
    // Request permission as the very first await so iOS Safari keeps user activation.
    if (permission === "default") {
      permission = await reqPerm();
    }
    if (permission !== "granted") {
      return {
        ok: false,
        permission,
        error:
          permission === "denied"
            ? "Notification permission is blocked in browser settings."
            : "Notification permission was not granted.",
      };
    }

    let publicKey = warmKey;
    if (!publicKey) {
      const keyInfo = await (deps.getVapidKey ?? getVapidPublicKey)();
      if (keyInfo.error || !keyInfo.enabled || !keyInfo.publicKey) {
        return {
          ok: false,
          permission,
          error: keyInfo.error ?? "Push notifications are not enabled on this server.",
        };
      }
      publicKey = keyInfo.publicKey;
    }

    try {
      applicationServerKey = urlBase64ToUint8Array(publicKey);
    } catch {
      return {
        ok: false,
        permission,
        error: "Invalid VAPID public key from server.",
      };
    }
  }

  const subscribeTimeoutMs = deps.timeoutMs ?? PUSH_SUBSCRIBE_TIMEOUT_MS;

  const postWithTimeout = async (
    body: SubscribePushRequest,
    expectedUserId?: string,
  ): Promise<PostSubscribeResult> => {
    if (deps.postSubscribe) {
      try {
        return await withTimeout(
          deps.postSubscribe(body, expectedUserId),
          subscribeTimeoutMs,
        );
      } catch {
        return {
          ok: false,
          error: "Could not save push subscription. Please try again.",
        };
      }
    }
    const controller =
      typeof AbortController !== "undefined" ? new AbortController() : null;
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      const req = defaultPostSubscribe(body, expectedUserId, controller?.signal);
      if (controller) {
        timer = setTimeout(() => controller.abort(), subscribeTimeoutMs);
      }
      return await withTimeout(req, subscribeTimeoutMs);
    } catch {
      return {
        ok: false,
        error: "Could not save push subscription. Please try again.",
      };
    } finally {
      if (timer !== undefined) clearTimeout(timer);
    }
  };

  return withPushLock(async () => {
    if (rawSub && createdLocally && deps.isStale?.()) {
      const staleSub = toDeviceSubscription(rawSub);
      await rollbackStaleLocalSubscription(staleSub, deps);
      return {
        ok: false,
        permission,
        error: "Session changed; notifications were not enabled.",
      };
    }

    // Fast-path subscriptions are created before acquiring `withPushLock` so
    // WebKit preserves user activation. Re-verify `getSubscription()` once
    // locked so a concurrent cross-tab cleanup cannot leave us saving a dead
    // endpoint.
    if (rawSub && createdLocally && activeReg) {
      let liveSub: BrowserPushSubscriptionLike | null;
      try {
        liveSub = await withTimeout(
          activeReg.pushManager.getSubscription(),
          subscribeTimeoutMs,
        );
      } catch {
        return {
          ok: false,
          permission,
          error: "Could not inspect browser push subscription.",
        };
      }
      if (
        !liveSub ||
        normalizeEndpoint(liveSub.endpoint) !== normalizeEndpoint(rawSub.endpoint)
      ) {
        if (deps.isStale?.()) {
          return {
            ok: false,
            permission,
            error: "Session changed; notifications were not enabled.",
          };
        }
        if (liveSub) {
          rawSub = liveSub;
          createdLocally = false;
        } else if (applicationServerKey) {
          try {
            rawSub = await withTimeout(
              activeReg.pushManager.subscribe({
                userVisibleOnly: true,
                applicationServerKey,
              }),
              subscribeTimeoutMs,
            );
            createdLocally = true;
          } catch {
            return {
              ok: false,
              permission,
              error: "Could not subscribe this browser to push notifications.",
            };
          }
        } else {
          rawSub = null;
        }
      }
    }

    if (!rawSub) {
      let reg: PushRegistrationLike | null;
      try {
        reg =
          activeReg ??
          (await withTimeout(
            (deps.getRegistration ?? defaultGetActiveRegistration)(),
            subscribeTimeoutMs,
          ));
      } catch {
        return {
          ok: false,
          permission,
          error: "Service Worker is not active yet. Reload and try again.",
        };
      }
      if (!reg) {
        return {
          ok: false,
          permission,
          error: "Service Worker is not active yet. Reload and try again.",
        };
      }
      activeReg = reg;

      try {
        rawSub = await withTimeout(
          reg.pushManager.getSubscription(),
          subscribeTimeoutMs,
        );
      } catch {
        return {
          ok: false,
          permission,
          error: "Could not inspect browser push subscription.",
        };
      }

      if (
        rawSub &&
        applicationServerKey &&
        rawSub.options?.applicationServerKey &&
        !arrayBuffersEqual(rawSub.options.applicationServerKey, applicationServerKey)
      ) {
        // VAPID key rotated: replace the stale browser subscription cleanly.
        const removed = await withTimeout(
          rawSub.unsubscribe().catch(() => false),
          subscribeTimeoutMs,
        ).catch(() => false);
        if (!removed) {
          return {
            ok: false,
            permission,
            error: "Could not remove the previous push subscription. Try again.",
          };
        }
        rawSub = null;
      }

      if (!rawSub && applicationServerKey) {
        try {
          rawSub = await withTimeout(
            reg.pushManager.subscribe({
              userVisibleOnly: true,
              applicationServerKey,
            }),
            subscribeTimeoutMs,
          );
        } catch {
          return {
            ok: false,
            permission,
            error: "Could not subscribe this browser to push notifications.",
          };
        }
        createdLocally = true;
      }
    }

    if (!rawSub) {
      return {
        ok: false,
        permission,
        error: "Could not subscribe this browser to push notifications.",
      };
    }

    let sub = toDeviceSubscription(rawSub);
    if (deps.isStale?.()) {
      if (createdLocally) {
        await rollbackStaleLocalSubscription(sub, deps);
      }
      return {
        ok: false,
        permission,
        error: "Session changed; notifications were not enabled.",
      };
    }
    if (!sub.endpoint || !sub.keys) {
      if (createdLocally) {
        await withTimeout(
          sub.unsubscribe().catch(() => false),
          subscribeTimeoutMs,
        ).catch(() => false);
      }
      return {
        ok: false,
        permission,
        error: "Browser returned an incomplete push subscription.",
      };
    }

    let saved = await postWithTimeout(
      {
        endpoint: sub.endpoint,
        keys: sub.keys,
      },
      deps.expectedUserId,
    );

    // If the server rejected a reused endpoint because another user owns it
    // (409 foreign) or this user previously revoked it (410 revoked), rotate
    // once locally to mint a fresh endpoint and retry the save.
    if (
      !saved.ok &&
      (saved.endpointForeign || saved.endpointRevoked) &&
      !saved.userMismatch &&
      !deps.isStale?.() &&
      activeReg &&
      applicationServerKey
    ) {
      const removed = await withTimeout(
        rawSub.unsubscribe().catch(() => false),
        subscribeTimeoutMs,
      ).catch(() => false);
      if (!removed) {
        return {
          ok: false,
          permission,
          error: "Could not replace the previous push subscription. Try again.",
        };
      }
      if (deps.isStale?.()) {
        return {
          ok: false,
          permission,
          error: "Session changed; notifications were not enabled.",
        };
      }
      try {
        rawSub = await withTimeout(
          activeReg.pushManager.subscribe({
            userVisibleOnly: true,
            applicationServerKey,
          }),
          subscribeTimeoutMs,
        );
      } catch {
        return {
          ok: false,
          permission,
          error: "Could not subscribe this browser to push notifications.",
        };
      }
      createdLocally = true;
      sub = toDeviceSubscription(rawSub);
      if (deps.isStale?.()) {
        await rollbackStaleLocalSubscription(sub, deps);
        return {
          ok: false,
          permission,
          error: "Session changed; notifications were not enabled.",
        };
      }
      if (!sub.endpoint || !sub.keys) {
        await withTimeout(
          sub.unsubscribe().catch(() => false),
          subscribeTimeoutMs,
        ).catch(() => false);
        return {
          ok: false,
          permission,
          error: "Browser returned an incomplete push subscription.",
        };
      }
      saved = await postWithTimeout(
        {
          endpoint: sub.endpoint,
          keys: sub.keys,
        },
        deps.expectedUserId,
      );
    }

    if (!saved.ok) {
      if (createdLocally) {
        if (deps.isStale?.() || saved.userMismatch) {
          await rollbackStaleLocalSubscription(sub, deps);
        } else {
          await sub.unsubscribe().catch(() => false);
        }
      }
      return {
        ok: false,
        permission,
        error: saved.error ?? "Could not save push subscription.",
      };
    }
    if (deps.isStale?.()) {
      if (createdLocally) {
        await rollbackStaleLocalSubscription(sub, deps);
      }
      return {
        ok: false,
        permission,
        error: "Session changed; notifications were not enabled.",
      };
    }

    return { ok: true, endpoint: sub.endpoint, permission };
  });
}

async function rollbackStaleLocalSubscription(
  sub: DevicePushSubscription,
  deps: PushLifecycleDeps,
): Promise<void> {
  if (deps.isActiveSession?.()) {
    const listSubs = deps.listSubscriptions ?? listServerSubscriptions;
    const timeoutMs = deps.timeoutMs ?? PUSH_CLEANUP_TIMEOUT_MS;
    try {
      const server = await withTimeout(listSubs(), timeoutMs);
      if (server.error || !server.subscriptions) {
        return;
      }
      const normalized = normalizeEndpoint(sub.endpoint);
      if (
        server.subscriptions.some(
          (item) => normalizeEndpoint(item.endpoint) === normalized,
        )
      ) {
        return;
      }
    } catch {
      return;
    }
  }
  await sub.unsubscribe().catch(() => false);
}

async function unsubscribeBounded(
  sub: { unsubscribe: () => Promise<boolean> },
  timeoutMs: number,
): Promise<InvalidateResult> {
  try {
    const ok = await withTimeout(sub.unsubscribe(), timeoutMs);
    return ok ? "invalidated" : "failed";
  } catch {
    return "failed";
  }
}

/**
 * Unsubscribes this device: revokes the server row first (bounded timeout,
 * guarded by X-Expected-User-Id when supplied), then tears down the browser
 * subscription locally unless the session changed or mismatched.
 */
export async function unsubscribeFromPush(
  deps: PushLifecycleDeps = {},
): Promise<UnsubscribePushResult> {
  pushMutationGen += 1;
  return withPushLock(async () => {
    if (deps.isStale?.()) {
      return {
        ok: false,
        error: "Session changed; notifications were not disabled.",
      };
    }

    const getReg = deps.getRegistration ?? defaultGetRegistration;
    const timeoutMs = deps.timeoutMs ?? PUSH_CLEANUP_TIMEOUT_MS;

    let rawSub: BrowserPushSubscriptionLike | null;
    try {
      const reg = await getReg();
      rawSub = reg ? await reg.pushManager.getSubscription() : null;
    } catch {
      return { ok: false, error: "Could not inspect browser push subscription." };
    }

    if (!rawSub) {
      return { ok: true };
    }

    const serverRes = await removeServerPushSubscription(rawSub.endpoint, deps);
    if (serverRes === "user_mismatch" || deps.isStale?.()) {
      return {
        ok: false,
        error: "Session changed; notifications were not disabled.",
      };
    }
    if (deps.expectedUserId && serverRes === "failed") {
      return {
        ok: false,
        error: "Could not confirm push revocation. Try again.",
      };
    }

    const localResult = await unsubscribeBounded(rawSub, timeoutMs);
    if (localResult !== "invalidated") {
      return {
        ok: false,
        error: "Could not unsubscribe this browser from push notifications.",
      };
    }
    return { ok: true };
  });
}

export async function sendTestNotification(
  deps: PushLifecycleDeps = {},
): Promise<TestPushResult> {
  const res = await (deps.postTest ?? defaultPostTest)();
  if (!res.ok || !res.result) {
    return { ok: false, error: res.error ?? "Could not send test notification." };
  }
  return {
    ok: true,
    sent: res.result.sent,
    failed: res.result.failed,
    removed: res.result.removed,
  };
}

export type CaptureSubscriptionResult =
  | { status: "found"; subscription: DevicePushSubscription }
  | { status: "absent" }
  | { status: "failed" };

/**
 * Auth-boundary helper: snapshots the browser's current push subscription
 * with a bounded timeout, distinguishing confirmed absence from lookup failure.
 */
export async function captureDeviceSubscription(
  deps: PushLifecycleDeps = {},
): Promise<CaptureSubscriptionResult> {
  const getReg = deps.getRegistration ?? defaultGetRegistration;
  const timeoutMs = deps.timeoutMs ?? PUSH_CLEANUP_TIMEOUT_MS;
  try {
    const reg = await withTimeout(getReg(), timeoutMs);
    if (!reg) return { status: "absent" };
    const rawSub = await withTimeout(reg.pushManager.getSubscription(), timeoutMs);
    if (!rawSub) return { status: "absent" };
    return { status: "found", subscription: toDeviceSubscription(rawSub) };
  } catch {
    return { status: "failed" };
  }
}

/**
 * Deletes and revokes this device's server push subscription row while the
 * session is active. Bounded timeout; never throws. Distinguishes a confirmed
 * active-user mismatch (`"user_mismatch"`) so callers abort local teardown.
 */
export async function removeServerPushSubscription(
  endpoint: string,
  deps: PushLifecycleDeps = {},
): Promise<RemoveServerPushResult> {
  if (!endpoint) return "failed";
  const timeoutMs = deps.timeoutMs ?? PUSH_CLEANUP_TIMEOUT_MS;
  const controller =
    !deps.postUnsubscribe && typeof AbortController !== "undefined"
      ? new AbortController()
      : null;
  let abortTimer: ReturnType<typeof setTimeout> | undefined;
  const run = async (): Promise<RemoveServerPushResult> => {
    if (deps.postUnsubscribe) {
      try {
        const res = await deps.postUnsubscribe(endpoint, deps.expectedUserId);
        if (typeof res === "string") return res;
        return res ? "removed" : "failed";
      } catch {
        return "failed";
      }
    }
    try {
      const { response } = await api.POST("/api/push/unsubscribe", {
        body: { endpoint },
        ...(controller ? { signal: controller.signal } : {}),
        ...(deps.expectedUserId
          ? { headers: { "X-Expected-User-Id": deps.expectedUserId } }
          : {}),
      });
      if (response.headers.get("x-user-mismatch") === "1") {
        return "user_mismatch";
      }
      return response.ok ? "removed" : "failed";
    } catch {
      return "failed";
    }
  };
  try {
    if (controller) {
      abortTimer = setTimeout(() => controller.abort(), timeoutMs);
    }
    return await withTimeout(run(), timeoutMs);
  } catch {
    return "failed";
  } finally {
    if (abortTimer !== undefined) clearTimeout(abortTimer);
  }
}

/**
 * Auth-boundary helper for shared-device user switches: tears down the exact
 * checked browser subscription locally ONLY when the newly active user does not
 * own it on the server and no concurrent push mutation or session change raced
 * with the check. Returns `"failed"` on transient lookup errors or races so the
 * caller retries on the next revalidation.
 */
export async function cleanupForeignDevicePushSubscription(
  deps: PushLifecycleDeps = {},
): Promise<InvalidateResult> {
  const startGen = pushMutationGen;
  return withPushLock(async () => {
    if (deps.isStale?.() || pushMutationGen !== startGen) {
      return "failed";
    }
    const getReg = deps.getRegistration ?? defaultGetRegistration;
    const listSubs = deps.listSubscriptions ?? listServerSubscriptions;
    const timeoutMs = deps.timeoutMs ?? PUSH_CLEANUP_TIMEOUT_MS;

    let rawSub: BrowserPushSubscriptionLike | null;
    try {
      const reg = await withTimeout(getReg(), timeoutMs);
      if (!reg) return "absent";
      rawSub = await withTimeout(reg.pushManager.getSubscription(), timeoutMs);
    } catch {
      return "failed";
    }
    if (!rawSub) return "absent";

    let server: { subscriptions?: PushSubscriptionItem[]; error?: string };
    try {
      server = await withTimeout(listSubs(), timeoutMs);
    } catch {
      return "failed";
    }
    if (server.error || !server.subscriptions) return "failed";
    if (deps.isStale?.() || pushMutationGen !== startGen) {
      return "failed";
    }
    const normalizedLocal = normalizeEndpoint(rawSub.endpoint);
    if (
      server.subscriptions.some(
        (item) => normalizeEndpoint(item.endpoint) === normalizedLocal,
      )
    ) {
      return "absent";
    }
    return unsubscribeBounded(rawSub, timeoutMs);
  });
}

/**
 * Auth-boundary delivery-safety primitive: locally `unsubscribe()` the browser
 * push subscription so queued or future pushes stop delivering on shared
 * devices even after session expiry (`401`) or sign-out. Bounded timeout;
 * never throws and never blocks auth state transitions or SSO redirects.
 */
export async function invalidateDevicePushSubscription(
  deps: PushLifecycleDeps = {},
  captured?: DevicePushSubscription,
): Promise<InvalidateResult> {
  const timeoutMs = deps.timeoutMs ?? PUSH_CLEANUP_TIMEOUT_MS;
  const getReg = deps.getRegistration ?? defaultGetRegistration;

  let capturedResult: InvalidateResult | null = null;
  if (captured) {
    capturedResult = await unsubscribeBounded(captured, timeoutMs);
  }

  let liveSub: BrowserPushSubscriptionLike | null = null;
  try {
    const reg = await withTimeout(getReg(), timeoutMs);
    if (reg) {
      liveSub = await withTimeout(reg.pushManager.getSubscription(), timeoutMs);
    }
  } catch {
    return capturedResult ?? "failed";
  }

  if (!liveSub) {
    return capturedResult ?? "absent";
  }
  if (
    captured &&
    normalizeEndpoint(liveSub.endpoint) === normalizeEndpoint(captured.endpoint)
  ) {
    return capturedResult ?? "invalidated";
  }
  const liveResult = await unsubscribeBounded(liveSub, timeoutMs);
  if (capturedResult === "failed" || liveResult === "failed") {
    return "failed";
  }
  return liveResult;
}
