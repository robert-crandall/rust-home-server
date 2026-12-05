import { describe, expect, it, vi } from "vitest";
import {
  invalidateDevicePushSubscription,
  isDeviceSubscribedOnServer,
  restoreServerPushSubscription,
  sendTestNotification,
  subscribeToPush,
  unsubscribeFromPush,
  urlBase64ToUint8Array,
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

    const postSubscribe = vi.fn(async () => ({ ok: true }));
    const captured = {
      endpoint: "https://push.example.com/sub/restore",
      keys: { p256dh: "BKey", auth: "Auth" },
      applicationServerKey: null,
      unsubscribe: async () => true,
    };

    // Skips restore if browser subscription changed to a different endpoint.
    const skipped = await restoreServerPushSubscription(captured, "user-1", {
      getRegistration: async () => ({
        pushManager: {
          getSubscription: async () =>
            makeFakeSub({ endpoint: "https://push.example.com/sub/other" }),
          subscribe: vi.fn(),
        },
      }),
      postSubscribe,
    });
    expect(skipped).toBe(false);
    expect(postSubscribe).not.toHaveBeenCalled();

    // Restores with expectedUserId when browser endpoint is still current.
    const restored = await restoreServerPushSubscription(captured, "user-1", {
      getRegistration: async () => ({
        pushManager: {
          getSubscription: async () =>
            makeFakeSub({
              endpoint: "https://push.example.com/sub/restore",
              p256dh: "BKey",
              auth: "Auth",
            }),
          subscribe: vi.fn(),
        },
      }),
      postSubscribe,
    });
    expect(restored).toBe(true);
    expect(postSubscribe).toHaveBeenCalledWith(
      {
        endpoint: "https://push.example.com/sub/restore",
        keys: { p256dh: "BKey", auth: "Auth" },
      },
      "user-1",
    );
  });
});
