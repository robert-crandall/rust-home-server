import { describe, expect, it, vi } from "vitest";
import {
  cleanupForeignDevicePushSubscription,
  getPushCapability,
  invalidateDevicePushSubscription,
  isDeviceSubscribedOnServer,
  isIosBrowser,
  isPushSupported,
  isStandalonePwa,
  removeServerPushSubscription,
  sendTestNotification,
  subscribeToPush,
  unsubscribeFromPush,
  urlBase64ToUint8Array,
  waitForActiveRegistration,
  type BrowserPushSubscriptionLike,
} from "./push";

function makeFakeSub(overrides?: {
  endpoint?: string;
  p256dh?: string;
  auth?: string;
  applicationServerKey?: ArrayBuffer | null;
  unsubscribe?: () => Promise<boolean>;
}): BrowserPushSubscriptionLike {
  const endpoint = overrides?.endpoint ?? "https://push.example.com/sub/1";
  const p256dh = overrides?.p256dh ?? "BTestKey";
  const auth = overrides?.auth ?? "TestAuth";
  return {
    endpoint,
    options: { applicationServerKey: overrides?.applicationServerKey ?? null },
    toJSON: () => ({ endpoint, keys: { p256dh, auth } }),
    unsubscribe: overrides?.unsubscribe ?? vi.fn(async () => true),
  };
}

describe("push helpers", () => {
  it("converts base64url VAPID public keys to Uint8Array", () => {
    const bytes = urlBase64ToUint8Array("AQID_-8");
    expect(Array.from(bytes)).toEqual([1, 2, 3, 255, 239]);
  });

  it("requests notification permission before any server/SW calls and saves a new subscription", async () => {
    const callOrder: string[] = [];
    const createdSub = makeFakeSub();
    const subscribe = vi.fn(async () => {
      callOrder.push("pushManager.subscribe");
      return createdSub;
    });
    const postSubscribe = vi.fn(async () => {
      callOrder.push("postSubscribe");
      return { ok: true };
    });

    const result = await subscribeToPush({
      isSupported: () => true,
      getPermission: () => "default",
      requestPermission: async () => {
        callOrder.push("requestPermission");
        return "granted";
      },
      getVapidKey: async () => {
        callOrder.push("getVapidKey");
        return { enabled: true, publicKey: "BAECAwQ" };
      },
      getRegistration: async () => ({
        pushManager: {
          getSubscription: async () => null,
          subscribe,
        },
      }),
      postSubscribe,
    });

    expect(result).toEqual({
      ok: true,
      endpoint: "https://push.example.com/sub/1",
      permission: "granted",
    });
    expect(callOrder).toEqual([
      "requestPermission",
      "getVapidKey",
      "pushManager.subscribe",
      "postSubscribe",
    ]);
  });

  it("rolls back only newly created subscriptions on failed server save and preserves existing ones", async () => {
    // 1. Newly created subscription IS rolled back locally if POST /api/push/subscribe fails.
    const createdUnsub = vi.fn(async () => true);
    const createdSub = makeFakeSub({ unsubscribe: createdUnsub });
    const failNew = await subscribeToPush({
      isSupported: () => true,
      getPermission: () => "granted",
      getVapidKey: async () => ({ enabled: true, publicKey: "BAECAwQ" }),
      getRegistration: async () => ({
        pushManager: {
          getSubscription: async () => null,
          subscribe: async () => createdSub,
        },
      }),
      postSubscribe: async () => ({ ok: false, error: "server 503" }),
    });
    expect(failNew.ok).toBe(false);
    expect(createdUnsub).toHaveBeenCalledTimes(1);

    // 2. Existing matching subscription is NOT torn down on transient server save failure.
    const keyBytes = urlBase64ToUint8Array("BAECAwQ");
    const existingUnsub = vi.fn(async () => true);
    const existingSub = makeFakeSub({
      applicationServerKey: keyBytes.buffer,
      unsubscribe: existingUnsub,
    });
    const failExisting = await subscribeToPush({
      isSupported: () => true,
      getPermission: () => "granted",
      getVapidKey: async () => ({ enabled: true, publicKey: "BAECAwQ" }),
      getRegistration: async () => ({
        pushManager: {
          getSubscription: async () => existingSub,
          subscribe: vi.fn(),
        },
      }),
      postSubscribe: async () => ({ ok: false, error: "network down" }),
    });
    expect(failExisting.ok).toBe(false);
    expect(existingUnsub).not.toHaveBeenCalled();
  });

  it("rotates stale local subscription when server VAPID public key changed", async () => {
    const oldKey = urlBase64ToUint8Array("AAAA");
    const oldUnsub = vi.fn(async () => true);
    const oldSub = makeFakeSub({
      endpoint: "https://push.example.com/sub/old",
      applicationServerKey: oldKey.buffer,
      unsubscribe: oldUnsub,
    });
    const newSub = makeFakeSub({ endpoint: "https://push.example.com/sub/new" });
    const subscribe = vi.fn(async () => newSub);
    const postSubscribe = vi.fn(async () => ({ ok: true }));

    const result = await subscribeToPush({
      isSupported: () => true,
      getPermission: () => "granted",
      getVapidKey: async () => ({ enabled: true, publicKey: "BBBB" }),
      getRegistration: async () => ({
        pushManager: {
          getSubscription: async () => oldSub,
          subscribe,
        },
      }),
      postSubscribe,
    });

    expect(result.ok).toBe(true);
    expect(result.endpoint).toBe("https://push.example.com/sub/new");
    expect(oldUnsub).toHaveBeenCalledTimes(1);
    expect(subscribe).toHaveBeenCalledTimes(1);
  });

  it("checks whether the device's local subscription still has a server row", async () => {
    const localSub = makeFakeSub({ endpoint: "https://push.example.com/sub/device" });
    const getRegistration = async () => ({
      pushManager: {
        getSubscription: async () => localSub,
        subscribe: vi.fn(),
      },
    });

    const present = await isDeviceSubscribedOnServer({
      getRegistration,
      listSubscriptions: async () => ({
        subscriptions: [
          {
            endpoint: "https://push.example.com/sub/device",
            createdAt: "2026-12-05T00:00:00Z",
          },
        ],
      }),
    });
    expect(present).toEqual({
      subscribed: true,
      endpoint: "https://push.example.com/sub/device",
    });

    const missing = await isDeviceSubscribedOnServer({
      getRegistration,
      listSubscriptions: async () => ({ subscriptions: [] }),
    });
    expect(missing).toEqual({
      subscribed: false,
      endpoint: "https://push.example.com/sub/device",
    });

    const rotatedSub = makeFakeSub({
      endpoint: "https://push.example.com/sub/rotated",
      applicationServerKey: urlBase64ToUint8Array("AAAA").buffer,
    });
    const rotated = await isDeviceSubscribedOnServer({
      vapidPublicKey: "BBBB",
      getRegistration: async () => ({
        pushManager: {
          getSubscription: async () => rotatedSub,
          subscribe: vi.fn(),
        },
      }),
      listSubscriptions: async () => ({
        subscriptions: [
          {
            endpoint: "https://push.example.com/sub/rotated",
            createdAt: "2026-12-05T00:00:00Z",
          },
        ],
      }),
    });
    expect(rotated).toEqual({
      subscribed: false,
      endpoint: "https://push.example.com/sub/rotated",
    });
  });

  it("unsubscribes server row before local browser teardown and sends test notifications", async () => {
    const order: string[] = [];
    const localSub = makeFakeSub({
      endpoint: "https://push.example.com/sub/unsub",
      unsubscribe: async () => {
        order.push("local.unsubscribe");
        return true;
      },
    });

    const unsubRes = await unsubscribeFromPush({
      getRegistration: async () => ({
        pushManager: {
          getSubscription: async () => localSub,
          subscribe: vi.fn(),
        },
      }),
      postUnsubscribe: async (endpoint) => {
        order.push(`server.unsubscribe:${endpoint}`);
        return true;
      },
    });
    expect(unsubRes.ok).toBe(true);
    expect(order).toEqual([
      "server.unsubscribe:https://push.example.com/sub/unsub",
      "local.unsubscribe",
    ]);

    const testRes = await sendTestNotification({
      postTest: async () => ({
        ok: true,
        result: { sent: 1, failed: 0, removed: 0 },
      }),
    });
    expect(testRes).toEqual({ ok: true, sent: 1, failed: 0, removed: 0 });
  });

  it("bounds hanging local unsubscribe and fences failed-logout restore with expected user and current endpoint", async () => {
    const hanging = await invalidateDevicePushSubscription({
      timeoutMs: 25,
      getRegistration: async () => ({
        pushManager: {
          getSubscription: async () =>
            makeFakeSub({
              unsubscribe: () => new Promise<boolean>(() => {}),
            }),
          subscribe: vi.fn(),
        },
      }),
    });
    expect(hanging).toBe("failed");

    // 409 endpointForeign and 410 endpointRevoked trigger a single local rotation + retry.
    for (const reason of ["foreign", "revoked"] as const) {
      const staleUnsub = vi.fn(async () => true);
      const staleSub = makeFakeSub({
        endpoint: `https://push.example.com/sub/${reason}-old`,
        unsubscribe: staleUnsub,
      });
      const freshSub = makeFakeSub({
        endpoint: `https://push.example.com/sub/${reason}-fresh`,
      });
      const subscribeSpy = vi.fn(async () => freshSub);
      const postSubscribe = vi
        .fn()
        .mockResolvedValueOnce({
          ok: false,
          error: reason === "foreign" ? "owned by another account" : "revoked",
          endpointForeign: reason === "foreign",
          endpointRevoked: reason === "revoked",
        })
        .mockResolvedValueOnce({ ok: true });

      const rotated = await subscribeToPush({
        isSupported: () => true,
        getPermission: () => "granted",
        getVapidKey: async () => ({ enabled: true, publicKey: "AAAA" }),
        getRegistration: async () => ({
          pushManager: {
            getSubscription: async () => staleSub,
            subscribe: subscribeSpy,
          },
        }),
        postSubscribe,
        expectedUserId: "user-1",
      });
      expect(rotated).toEqual({
        ok: true,
        endpoint: `https://push.example.com/sub/${reason}-fresh`,
        permission: "granted",
      });
      expect(staleUnsub).toHaveBeenCalledTimes(1);
      expect(subscribeSpy).toHaveBeenCalledTimes(1);
      expect(postSubscribe).toHaveBeenCalledTimes(2);
    }

    // userMismatch on unsubscribe aborts WITHOUT calling local rawSub.unsubscribe().
    const mismatchUnsub = vi.fn(async () => true);
    const postUnsub = vi.fn(async () => "user_mismatch" as const);
    const mismatchRes = await unsubscribeFromPush({
      expectedUserId: "user-1",
      getRegistration: async () => ({
        pushManager: {
          getSubscription: async () =>
            makeFakeSub({
              endpoint: "https://push.example.com/sub/other-user",
              unsubscribe: mismatchUnsub,
            }),
          subscribe: vi.fn(),
        },
      }),
      postUnsubscribe: postUnsub,
    });
    expect(mismatchRes.ok).toBe(false);
    expect(postUnsub).toHaveBeenCalledWith(
      "https://push.example.com/sub/other-user",
      "user-1",
    );
    expect(mismatchUnsub).not.toHaveBeenCalled();

    // removeServerPushSubscription returns "failed" on timeout.
    const timedOut = await removeServerPushSubscription(
      "https://push.example.com/sub/slow",
      {
        timeoutMs: 15,
        postUnsubscribe: () => new Promise<boolean>(() => {}),
      },
    );
    expect(timedOut).toBe("failed");

    // Concurrent subscribeToPush invalidates an in-flight cleanupForeignDevicePushSubscription via pushMutationGen.
    let releaseForeignList!: () => void;
    const concurrentSubUnsub = vi.fn(async () => true);
    const concurrentSub = makeFakeSub({
      endpoint: "https://push.example.com/sub/concurrent",
      unsubscribe: concurrentSubUnsub,
    });
    const cleanupPromise = cleanupForeignDevicePushSubscription({
      getRegistration: async () => ({
        pushManager: {
          getSubscription: async () => concurrentSub,
          subscribe: vi.fn(),
        },
      }),
      listSubscriptions: () =>
        new Promise((resolve) => {
          releaseForeignList = () => resolve({ subscriptions: [] });
        }),
    });
    // Wait until cleanupForeignDevicePushSubscription is blocked in listSubscriptions.
    await new Promise((r) => setTimeout(r, 10));
    const subPromise = subscribeToPush({
      isSupported: () => true,
      getPermission: () => "granted",
      getVapidKey: async () => ({ enabled: true, publicKey: "AAAA" }),
      getRegistration: async () => ({
        pushManager: {
          getSubscription: async () => concurrentSub,
          subscribe: vi.fn(),
        },
      }),
      postSubscribe: async () => ({ ok: true }),
    });
    releaseForeignList();
    expect(await cleanupPromise).toBe("failed");
    expect((await subPromise).ok).toBe(true);
    expect(concurrentSubUnsub).not.toHaveBeenCalled();
  });

  it("handles failed rotation unsubscribe, pushManager.subscribe rejection, and foreign-subscription cleanup", async () => {
    const oldKey = urlBase64ToUint8Array("AAAA");
    const stuckSub = makeFakeSub({
      applicationServerKey: oldKey.buffer,
      unsubscribe: vi.fn(async () => false),
    });
    const subscribeSpy = vi.fn();
    const rotFail = await subscribeToPush({
      isSupported: () => true,
      getPermission: () => "granted",
      getVapidKey: async () => ({ enabled: true, publicKey: "BBBB" }),
      getRegistration: async () => ({
        pushManager: {
          getSubscription: async () => stuckSub,
          subscribe: subscribeSpy,
        },
      }),
    });
    expect(rotFail.ok).toBe(false);
    expect(subscribeSpy).not.toHaveBeenCalled();

    const subReject = await subscribeToPush({
      isSupported: () => true,
      getPermission: () => "granted",
      getVapidKey: async () => ({ enabled: true, publicKey: "BBBB" }),
      getRegistration: async () => ({
        pushManager: {
          getSubscription: async () => null,
          subscribe: async () => {
            throw new Error("push service unreachable");
          },
        },
      }),
    });
    expect(subReject.ok).toBe(false);
    expect(subReject.error).toMatch(/Could not subscribe/);

    const getSubReject = await subscribeToPush({
      isSupported: () => true,
      getPermission: () => "granted",
      getVapidKey: async () => ({ enabled: true, publicKey: "BBBB" }),
      getRegistration: async () => ({
        pushManager: {
          getSubscription: async () => {
            throw new Error("push manager error");
          },
          subscribe: vi.fn(),
        },
      }),
    });
    expect(getSubReject).toEqual({
      ok: false,
      permission: "granted",
      error: "Could not inspect browser push subscription.",
    });

    // Preserves subscription already owned by new user; invalidates foreign subscription.
    const ownedUnsub = vi.fn(async () => true);
    const ownedSub = makeFakeSub({
      endpoint: "https://push.example.com/sub/owned",
      unsubscribe: ownedUnsub,
    });
    expect(
      await cleanupForeignDevicePushSubscription({
        getRegistration: async () => ({
          pushManager: {
            getSubscription: async () => ownedSub,
            subscribe: vi.fn(),
          },
        }),
        listSubscriptions: async () => ({
          subscriptions: [
            {
              endpoint: "https://push.example.com/sub/owned",
              createdAt: "2026-12-05T00:00:00Z",
            },
          ],
        }),
      }),
    ).toBe("absent");
    expect(ownedUnsub).not.toHaveBeenCalled();

    // Failed or timed-out ownership lookup returns "failed" so AuthProvider retries on next revalidation.
    expect(
      await cleanupForeignDevicePushSubscription({
        getRegistration: async () => ({
          pushManager: {
            getSubscription: async () => ownedSub,
            subscribe: vi.fn(),
          },
        }),
        listSubscriptions: async () => ({ error: "server 500" }),
      }),
    ).toBe("failed");
    expect(
      await cleanupForeignDevicePushSubscription({
        timeoutMs: 20,
        getRegistration: async () => ({
          pushManager: {
            getSubscription: async () => ownedSub,
            subscribe: vi.fn(),
          },
        }),
        listSubscriptions: () => new Promise(() => {}),
      }),
    ).toBe("failed");

    // Stalled server unsubscribe in unsubscribeFromPush still proceeds to local teardown when expectedUserId is omitted.
    const stalledLocalUnsub = vi.fn(async () => true);
    const stalledRes = await unsubscribeFromPush({
      timeoutMs: 20,
      getRegistration: async () => ({
        pushManager: {
          getSubscription: async () =>
            makeFakeSub({
              endpoint: "https://push.example.com/sub/stalled",
              unsubscribe: stalledLocalUnsub,
            }),
          subscribe: vi.fn(),
        },
      }),
      postUnsubscribe: () => new Promise<boolean>(() => {}),
    });
    expect(stalledRes.ok).toBe(true);
    expect(stalledLocalUnsub).toHaveBeenCalledTimes(1);

    // When expectedUserId IS supplied, a timed-out/failed server revoke must NOT tear down the browser subscription.
    const guardedLocalUnsub = vi.fn(async () => true);
    const guardedRes = await unsubscribeFromPush({
      timeoutMs: 20,
      expectedUserId: "user-a",
      getRegistration: async () => ({
        pushManager: {
          getSubscription: async () =>
            makeFakeSub({
              endpoint: "https://push.example.com/sub/guarded",
              unsubscribe: guardedLocalUnsub,
            }),
          subscribe: vi.fn(),
        },
      }),
      postUnsubscribe: () => new Promise<boolean>(() => {}),
    });
    expect(guardedRes).toEqual({
      ok: false,
      error: "Could not confirm push revocation. Try again.",
    });
    expect(guardedLocalUnsub).not.toHaveBeenCalled();

    // invalidateDevicePushSubscription tears down BOTH captured E1 and a live replacement E2.
    const e1Unsub = vi.fn(async () => true);
    const e2Unsub = vi.fn(async () => true);
    const e2Sub = makeFakeSub({
      endpoint: "https://push.example.com/sub/live-e2",
      unsubscribe: e2Unsub,
    });
    const invBoth = await invalidateDevicePushSubscription(
      {
        getRegistration: async () => ({
          pushManager: {
            getSubscription: async () => e2Sub,
            subscribe: vi.fn(),
          },
        }),
      },
      {
        endpoint: "https://push.example.com/sub/captured-e1",
        keys: { p256dh: "BTestKey", auth: "TestAuth" },
        applicationServerKey: null,
        unsubscribe: e1Unsub,
      },
    );
    expect(invBoth).toBe("invalidated");
    expect(e1Unsub).toHaveBeenCalledTimes(1);
    expect(e2Unsub).toHaveBeenCalledTimes(1);

    // invalidateDevicePushSubscription skips live browser teardown when session became stale.
    const staleLiveUnsub = vi.fn(async () => true);
    const invStale = await invalidateDevicePushSubscription({
      isStale: () => true,
      getRegistration: async () => ({
        pushManager: {
          getSubscription: async () =>
            makeFakeSub({
              endpoint: "https://push.example.com/sub/replacement-live",
              unsubscribe: staleLiveUnsub,
            }),
          subscribe: vi.fn(),
        },
      }),
    });
    expect(invStale).toBe("absent");
    expect(staleLiveUnsub).not.toHaveBeenCalled();

    // invalidateDevicePushSubscription returns "failed" if live inspection throws even when captured succeeded.
    const capturedOkUnsub = vi.fn(async () => true);
    const invLiveErr = await invalidateDevicePushSubscription(
      {
        getRegistration: async () => {
          throw new Error("sw lookup failed");
        },
      },
      {
        endpoint: "https://push.example.com/sub/captured-ok",
        keys: { p256dh: "", auth: "" },
        applicationServerKey: null,
        unsubscribe: capturedOkUnsub,
      },
    );
    expect(capturedOkUnsub).toHaveBeenCalledTimes(1);
    expect(invLiveErr).toBe("failed");

    // Stalled getRegistration() in unsubscribeFromPush times out cleanly and releases withPushLock.
    const stalledLookupRes = await unsubscribeFromPush({
      timeoutMs: 20,
      getRegistration: () => new Promise(() => {}),
    });
    expect(stalledLookupRes).toEqual({
      ok: false,
      error: "Could not inspect browser push subscription.",
    });
    expect(
      await cleanupForeignDevicePushSubscription({
        getRegistration: async () => null,
      }),
    ).toBe("absent");

    const foreignUnsub = vi.fn(async () => true);
    const foreignSub = makeFakeSub({
      endpoint: "https://push.example.com/sub/foreign",
      unsubscribe: foreignUnsub,
    });
    const replacementUnsub = vi.fn(async () => true);
    const replacementSub = makeFakeSub({
      endpoint: "https://push.example.com/sub/replacement",
      unsubscribe: replacementUnsub,
    });
    let currentBrowserSub: BrowserPushSubscriptionLike = foreignSub;
    expect(
      await cleanupForeignDevicePushSubscription({
        getRegistration: async () => ({
          pushManager: {
            getSubscription: async () => currentBrowserSub,
            subscribe: vi.fn(),
          },
        }),
        listSubscriptions: async () => {
          // Simulate another tab rotating to a new user's subscription while listSubscriptions is in flight.
          currentBrowserSub = replacementSub;
          return { subscriptions: [] };
        },
      }),
    ).toBe("invalidated");
    expect(foreignUnsub).toHaveBeenCalledTimes(1);
    expect(replacementUnsub).not.toHaveBeenCalled();
  });

  it("reports browser push capability and iOS Home Screen install requirements", () => {
    const origUa = Object.getOwnPropertyDescriptor(navigator, "userAgent");
    const origTouch = Object.getOwnPropertyDescriptor(navigator, "maxTouchPoints");
    const origStandalone = Object.getOwnPropertyDescriptor(navigator, "standalone");
    const origMatchMedia = window.matchMedia;
    const origSw = Object.getOwnPropertyDescriptor(navigator, "serviceWorker");
    const origPm = Object.getOwnPropertyDescriptor(window, "PushManager");
    const origNotif = Object.getOwnPropertyDescriptor(window, "Notification");

    try {
      // Missing browser APIs report unsupported.
      delete (navigator as unknown as Record<string, unknown>).serviceWorker;
      expect(isPushSupported()).toBe(false);
      expect(getPushCapability().permission).toBe("unsupported");

      // iPhone outside standalone mode requires Home Screen install.
      Object.defineProperty(navigator, "userAgent", {
        configurable: true,
        value: "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X)",
      });
      Object.defineProperty(navigator, "standalone", {
        configurable: true,
        value: false,
      });
      window.matchMedia = vi.fn(() => ({ matches: false }) as MediaQueryList);
      expect(isIosBrowser()).toBe(true);
      expect(isStandalonePwa()).toBe(false);
      expect(getPushCapability().requiresHomeScreenInstall).toBe(true);

      // Desktop-mode iPad in standalone mode does not require install.
      Object.defineProperty(navigator, "userAgent", {
        configurable: true,
        value: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)",
      });
      Object.defineProperty(navigator, "maxTouchPoints", {
        configurable: true,
        value: 5,
      });
      Object.defineProperty(navigator, "standalone", {
        configurable: true,
        value: true,
      });
      expect(isIosBrowser()).toBe(true);
      expect(isStandalonePwa()).toBe(true);
      expect(getPushCapability().requiresHomeScreenInstall).toBe(false);

      // Supported browser with matchMedia standalone reports granted permission.
      Object.defineProperty(navigator, "serviceWorker", {
        configurable: true,
        value: {},
      });
      Object.defineProperty(window, "PushManager", {
        configurable: true,
        value: function PushManager() {},
      });
      Object.defineProperty(window, "Notification", {
        configurable: true,
        value: { permission: "granted" },
      });
      Object.defineProperty(navigator, "standalone", {
        configurable: true,
        value: false,
      });
      window.matchMedia = vi.fn(() => ({ matches: true }) as MediaQueryList);
      expect(isStandalonePwa()).toBe(true);
      expect(getPushCapability()).toEqual({
        supported: true,
        permission: "granted",
        requiresHomeScreenInstall: false,
      });
    } finally {
      window.matchMedia = origMatchMedia;
      for (const [target, key, desc] of [
        [navigator, "userAgent", origUa],
        [navigator, "maxTouchPoints", origTouch],
        [navigator, "standalone", origStandalone],
        [navigator, "serviceWorker", origSw],
        [window, "PushManager", origPm],
        [window, "Notification", origNotif],
      ] as const) {
        if (desc) {
          Object.defineProperty(target, key, desc);
        } else {
          delete (target as unknown as Record<string, unknown>)[key];
        }
      }
    }
  });

  it("subscribes directly in one tap when VAPID key and active registration are pre-warmed", async () => {
    const requestPermission = vi.fn(async () => "granted" as NotificationPermission);
    const getVapidKey = vi.fn(async () => ({ enabled: true, publicKey: "BAECAwQ" }));
    const createdSub = makeFakeSub({ endpoint: "https://web.push.apple.com/one-tap" });
    let activeSub: BrowserPushSubscriptionLike | null = null;
    const subscribe = vi.fn(async () => {
      activeSub = createdSub;
      return createdSub;
    });
    const postSubscribe = vi.fn(async () => ({ ok: true }));

    const resultPromise = subscribeToPush({
      isSupported: () => true,
      getPermission: () => "default",
      requestPermission,
      getVapidKey,
      vapidPublicKey: "BAECAwQ",
      activeRegistration: {
        active: {} as ServiceWorker,
        pushManager: {
          getSubscription: vi.fn(async () => activeSub),
          subscribe,
        },
      },
      postSubscribe,
      expectedUserId: "user-1",
    });
    // Must invoke pushManager.subscribe() synchronously before any await so WebKit preserves user activation.
    expect(subscribe).toHaveBeenCalledTimes(1);

    const result = await resultPromise;
    expect(result).toEqual({
      ok: true,
      endpoint: "https://web.push.apple.com/one-tap",
      permission: "granted",
    });
    expect(requestPermission).not.toHaveBeenCalled();
    expect(getVapidKey).not.toHaveBeenCalled();
    expect(postSubscribe).toHaveBeenCalledWith(
      {
        endpoint: "https://web.push.apple.com/one-tap",
        keys: { p256dh: "BTestKey", auth: "TestAuth" },
      },
      "user-1",
    );

    // Re-verifies getSubscription() inside withPushLock if another tab cleaned up the
    // fast-path subscription before enrollment acquired the lock, re-subscribing instead of posting a dead endpoint.
    let racedCurrentSub: BrowserPushSubscriptionLike | null = null;
    let racedSubCalls = 0;
    const racedDeadSub = makeFakeSub({ endpoint: "https://web.push.apple.com/raced-dead" });
    const racedFreshSub = makeFakeSub({ endpoint: "https://web.push.apple.com/raced-fresh" });
    const racedSubscribe = vi.fn(async () => {
      racedSubCalls += 1;
      if (racedSubCalls === 1) {
        // Simulate another tab unsubscribing immediately before lock acquisition.
        racedCurrentSub = null;
        return racedDeadSub;
      }
      racedCurrentSub = racedFreshSub;
      return racedFreshSub;
    });
    const racedPost = vi.fn(async () => ({ ok: true }));
    const racedRes = await subscribeToPush({
      isSupported: () => true,
      getPermission: () => "default",
      vapidPublicKey: "BAECAwQ",
      activeRegistration: {
        active: {} as ServiceWorker,
        pushManager: {
          getSubscription: vi.fn(async () => racedCurrentSub),
          subscribe: racedSubscribe,
        },
      },
      postSubscribe: racedPost,
    });
    expect(racedRes.ok).toBe(true);
    expect(racedRes.endpoint).toBe("https://web.push.apple.com/raced-fresh");
    expect(racedSubscribe).toHaveBeenCalledTimes(2);
    expect(racedPost).toHaveBeenCalledWith(
      {
        endpoint: "https://web.push.apple.com/raced-fresh",
        keys: { p256dh: "BTestKey", auth: "TestAuth" },
      },
      undefined,
    );

    // Stalled postSubscribe + stalled rollback sub.unsubscribe() both time out and release withPushLock.
    const stalledUnsub = vi.fn(() => new Promise<boolean>(() => {}));
    const stalledSub = makeFakeSub({
      endpoint: "https://web.push.apple.com/stalled-save",
      unsubscribe: stalledUnsub,
    });
    let stalledActive: BrowserPushSubscriptionLike | null = null;
    const stalledSaveRes = await subscribeToPush({
      isSupported: () => true,
      getPermission: () => "granted",
      vapidPublicKey: "BAECAwQ",
      timeoutMs: 25,
      activeRegistration: {
        active: {} as ServiceWorker,
        pushManager: {
          getSubscription: vi.fn(async () => stalledActive),
          subscribe: vi.fn(async () => {
            stalledActive = stalledSub;
            return stalledSub;
          }),
        },
      },
      postSubscribe: () => new Promise(() => {}),
    });
    expect(stalledSaveRes.ok).toBe(false);
    expect(stalledSaveRes.error).toContain("Could not save push subscription");
    expect(stalledUnsub).toHaveBeenCalledTimes(1);
    // Lock must now be free for immediate cleanup.
    expect(
      await cleanupForeignDevicePushSubscription({
        getRegistration: async () => null,
      }),
    ).toBe("absent");

    // Non-fast-path stale session checked on lock entry skips pushManager inspection entirely.
    const staleEntryGetSub = vi.fn(async () => null);
    const staleEntryRes = await subscribeToPush({
      isSupported: () => true,
      getPermission: () => "granted",
      vapidPublicKey: "BAECAwQ",
      activeRegistration: {
        active: {} as ServiceWorker,
        pushManager: {
          getSubscription: staleEntryGetSub,
          subscribe: vi.fn(),
        },
      },
      isStale: () => true,
    });
    expect(staleEntryRes.ok).toBe(false);
    expect(staleEntryGetSub).not.toHaveBeenCalled();

    // Reports blocked permission if user declines the native prompt inside subscribe().
    let perm: NotificationPermission = "default";
    const deniedRes = await subscribeToPush({
      isSupported: () => true,
      getPermission: () => perm,
      vapidPublicKey: "BAECAwQ",
      activeRegistration: {
        active: {} as ServiceWorker,
        pushManager: {
          getSubscription: vi.fn(async () => null),
          subscribe: vi.fn(async () => {
            perm = "denied";
            throw new DOMException("User denied push permission", "NotAllowedError");
          }),
        },
      },
    });
    expect(deniedRes).toEqual({
      ok: false,
      permission: "denied",
      error: "Notification permission is blocked in browser settings.",
    });

    // Stale session before postSubscribe skips server write and tears down local sub.
    const staleUnsub = vi.fn(async () => true);
    const stalePost = vi.fn(async () => ({ ok: true }));
    const staleBeforeSave = await subscribeToPush({
      isSupported: () => true,
      getPermission: () => "default",
      vapidPublicKey: "BAECAwQ",
      activeRegistration: {
        active: {} as ServiceWorker,
        pushManager: {
          getSubscription: vi.fn(async () => null),
          subscribe: vi.fn(async () => makeFakeSub({ unsubscribe: staleUnsub })),
        },
      },
      isStale: () => true,
      postSubscribe: stalePost,
    });
    expect(staleBeforeSave.ok).toBe(false);
    expect(stalePost).not.toHaveBeenCalled();
    expect(staleUnsub).toHaveBeenCalledTimes(1);

    // Stale session after postSubscribe tears down the newly created local sub.
    let becameStale = false;
    const lateStaleUnsub = vi.fn(async () => true);
    const lateStaleSub = makeFakeSub({ unsubscribe: lateStaleUnsub });
    let lateStaleActive: BrowserPushSubscriptionLike | null = null;
    const staleAfterSave = await subscribeToPush({
      isSupported: () => true,
      getPermission: () => "default",
      vapidPublicKey: "BAECAwQ",
      activeRegistration: {
        active: {} as ServiceWorker,
        pushManager: {
          getSubscription: vi.fn(async () => lateStaleActive),
          subscribe: vi.fn(async () => {
            lateStaleActive = lateStaleSub;
            return lateStaleSub;
          }),
        },
      },
      isStale: () => becameStale,
      postSubscribe: async () => {
        becameStale = true;
        return { ok: true };
      },
    });
    expect(staleAfterSave.ok).toBe(false);
    expect(lateStaleUnsub).toHaveBeenCalledTimes(1);

    // Account switch where the newly active user already claimed the same endpoint
    // preserves that browser subscription instead of tearing it down.
    const claimedUnsub = vi.fn(async () => true);
    const claimedSwitch = await subscribeToPush({
      isSupported: () => true,
      getPermission: () => "default",
      vapidPublicKey: "BAECAwQ",
      activeRegistration: {
        active: {} as ServiceWorker,
        pushManager: {
          getSubscription: vi.fn(async () => null),
          subscribe: vi.fn(async () =>
            makeFakeSub({
              endpoint: "https://web.push.apple.com/claimed-by-b",
              unsubscribe: claimedUnsub,
            }),
          ),
        },
      },
      isStale: () => true,
      isActiveSession: () => true,
      listSubscriptions: async () => ({
        subscriptions: [
          {
            endpoint: "https://web.push.apple.com/claimed-by-b",
            createdAt: "2026-12-06T00:00:00Z",
          },
        ],
      }),
    });
    expect(claimedSwitch.ok).toBe(false);
    expect(claimedUnsub).not.toHaveBeenCalled();

    // Account switch where the newly active user does NOT own the endpoint still unsubscribes it.
    let switchedAfterSave = false;
    const unclaimedUnsub = vi.fn(async () => true);
    const unclaimedSub = makeFakeSub({
      endpoint: "https://web.push.apple.com/unclaimed",
      unsubscribe: unclaimedUnsub,
    });
    let unclaimedActive: BrowserPushSubscriptionLike | null = null;
    const unclaimedSwitch = await subscribeToPush({
      isSupported: () => true,
      getPermission: () => "default",
      vapidPublicKey: "BAECAwQ",
      activeRegistration: {
        active: {} as ServiceWorker,
        pushManager: {
          getSubscription: vi.fn(async () => unclaimedActive),
          subscribe: vi.fn(async () => {
            unclaimedActive = unclaimedSub;
            return unclaimedSub;
          }),
        },
      },
      isStale: () => switchedAfterSave,
      isActiveSession: () => true,
      postSubscribe: async () => {
        switchedAfterSave = true;
        return { ok: true };
      },
      listSubscriptions: async () => ({ subscriptions: [] }),
    });
    expect(unclaimedSwitch.ok).toBe(false);
    expect(unclaimedUnsub).toHaveBeenCalledTimes(1);
  });

  it("recovers Service Worker registration in waitForActiveRegistration and bounds rejecting/stalled hooks", async () => {
    const fakeReg = (active: boolean) =>
      ({ active: active ? ({} as ServiceWorker) : null }) as ServiceWorkerRegistration;
    const neverReady = () => new Promise<ServiceWorkerRegistration>(() => {});

    let activated = false;
    const register = vi.fn(async () => {
      activated = true;
      return fakeReg(false);
    });
    const reg = await waitForActiveRegistration({
      getRegistration: async () => (activated ? fakeReg(true) : undefined),
      ready: neverReady,
      register,
      timeoutMs: 1000,
      pollIntervalMs: 5,
    });
    expect(reg.active).toBeTruthy();
    expect(register).toHaveBeenCalledTimes(1);

    const skippedRegister = vi.fn(async () => fakeReg(true));
    let polls = 0;
    const reg2 = await waitForActiveRegistration({
      getRegistration: async () => {
        polls += 1;
        return polls >= 2
          ? fakeReg(true)
          : ({ active: null, installing: {} } as unknown as ServiceWorkerRegistration);
      },
      ready: neverReady,
      register: skippedRegister,
      timeoutMs: 1000,
      pollIntervalMs: 5,
    });
    expect(reg2.active).toBeTruthy();
    expect(skippedRegister).not.toHaveBeenCalled();

    const rejectingRegister = vi.fn(async () => {
      throw new Error("register failed");
    });
    await expect(
      waitForActiveRegistration({
        getRegistration: async () => undefined,
        ready: neverReady,
        register: rejectingRegister,
        timeoutMs: 35,
        pollIntervalMs: 10,
      }),
    ).rejects.toThrow(/did not become active/);

    const stalledRegister = vi.fn(
      () => new Promise<ServiceWorkerRegistration | undefined>(() => {}),
    );
    await expect(
      waitForActiveRegistration({
        getRegistration: async () => undefined,
        ready: neverReady,
        register: stalledRegister,
        timeoutMs: 35,
        pollIntervalMs: 10,
      }),
    ).rejects.toThrow(/did not become active/);

    const skippedOnStalledFirst = vi.fn(async () => fakeReg(true));
    await expect(
      waitForActiveRegistration({
        getRegistration: () => new Promise<ServiceWorkerRegistration | undefined>(() => {}),
        ready: neverReady,
        register: skippedOnStalledFirst,
        timeoutMs: 35,
        pollIntervalMs: 10,
      }),
    ).rejects.toThrow(/did not become active/);
    expect(skippedOnStalledFirst).not.toHaveBeenCalled();

    let lookupCalls = 0;
    await expect(
      waitForActiveRegistration({
        getRegistration: () => {
          lookupCalls += 1;
          return lookupCalls === 1
            ? Promise.resolve(undefined)
            : new Promise<ServiceWorkerRegistration | undefined>(() => {});
        },
        ready: neverReady,
        timeoutMs: 35,
        pollIntervalMs: 5,
      }),
    ).rejects.toThrow(/did not become active/);

    // Installing worker that fails after initial lookup triggers once-only recovery during polling.
    let phase = 0;
    const recoverAfterInstallFail = vi.fn(async () => {
      phase = 2;
      return fakeReg(false);
    });
    const recoveredReg = await waitForActiveRegistration({
      getRegistration: async () => {
        if (phase === 0) {
          phase = 1;
          return { active: null, installing: {} } as unknown as ServiceWorkerRegistration;
        }
        if (phase === 1) {
          return undefined;
        }
        return fakeReg(true);
      },
      ready: neverReady,
      register: recoverAfterInstallFail,
      timeoutMs: 1000,
      pollIntervalMs: 5,
    });
    expect(recoveredReg.active).toBeTruthy();
    expect(recoverAfterInstallFail).toHaveBeenCalledTimes(1);
  });
});
