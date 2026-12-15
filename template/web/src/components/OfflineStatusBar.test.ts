import { flushSync, mount, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import App from "../App.svelte";
import type { User } from "../lib/api/client";
import { openOfflineStorage } from "../lib/offline/storage";
import {
  createOfflineStore,
  hasSwAutoReloadVeto,
  notifySwUpdateReady,
  type OfflineStore,
} from "../lib/offline/store.svelte";
import ProviderHarness from "../test/ProviderHarness.svelte";

const DEMO_USER: User = {
  id: "00000000-0000-0000-0000-0000000000aa",
  email: "alice@example.com",
  name: "Alice",
  timezone: "UTC",
  createdAt: "2026-04-20T00:00:00Z",
  updatedAt: "2026-04-20T00:00:00.000000Z",
};

function jsonResp(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

async function waitFor(assertion: () => void, timeoutMs = 1500): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  let lastError: unknown;
  while (Date.now() < deadline) {
    flushSync();
    try {
      assertion();
      return;
    } catch (err) {
      lastError = err;
      await new Promise((resolve) => setTimeout(resolve, 10));
    }
  }
  throw lastError;
}

describe("Offline AuthProvider & OfflineStatusBar", () => {
  let app: Record<string, unknown> | undefined;

  beforeEach(() => {
    window.appTheme = {
      choices: [
        { value: "system", label: "System" },
        { value: "light", label: "Light" },
        { value: "dark", label: "Dark" },
      ],
      get: () => "system",
      set: () => {},
    };
  });

  afterEach(() => {
    if (app) {
      unmount(app);
      app = undefined;
    }
    vi.restoreAllMocks();
  });

  it("keeps signed-in user in AppShell on cold offline launch without flashing AuthScreen", async () => {
    localStorage.setItem(
      "home-app:auth:v1",
      JSON.stringify({
        user: DEMO_USER,
        registrationOpen: false,
        cloudflareAccessEnabled: false,
      }),
    );

    vi.spyOn(globalThis, "fetch").mockRejectedValue(new TypeError("Failed to fetch"));

    const host = document.createElement("div");
    document.body.appendChild(host);
    app = mount(App, { target: host });
    flushSync();

    // Hydrated synchronously from snapshot before any network response settles.
    expect(host.querySelector("h1")?.textContent).toBe("Ready for Home App");

    await waitFor(() => {
      expect(host.querySelector("h1")?.textContent).toBe("Ready for Home App");
    });
  });

  it("clears auth and read cache on real 401 while preserving queued outbox items", async () => {
    localStorage.setItem(
      "home-app:auth:v1",
      JSON.stringify({
        user: DEMO_USER,
        registrationOpen: false,
        cloudflareAccessEnabled: false,
      }),
    );

    const storage = await openOfflineStorage(DEMO_USER.id);
    await storage.putCache({ key: "/api/demo", data: { secret: 1 }, cachedAt: Date.now() });
    await storage.putOutbox({
      id: "ob-1",
      seq: 1,
      lane: "global",
      method: "POST",
      path: "/api/items",
      body: { title: "Do not lose me" },
      label: "Create item",
      idempotencyKey: "idem-1",
      status: "pending",
      attempts: 0,
      createdAt: Date.now(),
      updatedAt: Date.now(),
    });

    vi.spyOn(globalThis, "fetch").mockImplementation(async (input) => {
      const url = new URL(input instanceof Request ? input.url : String(input));
      if (url.pathname === "/api/app") {
        return jsonResp({ registrationOpen: false, cloudflareAccessEnabled: false });
      }
      return jsonResp({ error: "authentication required" }, 401);
    });

    const host = document.createElement("div");
    document.body.appendChild(host);
    app = mount(App, { target: host });

    await waitFor(() => {
      expect(host.querySelector("h1")?.textContent).toBe("Sign in");
    });

    expect(localStorage.getItem("home-app:auth:v1")).toBeNull();
    expect(await storage.getCache("/api/demo")).toBeNull();
    expect(await storage.listOutbox()).toHaveLength(1);
  });

  it("surfaces Cloudflare Access expiry without kicking user out or deleting outbox", async () => {
    localStorage.setItem(
      "home-app:auth:v1",
      JSON.stringify({
        user: DEMO_USER,
        registrationOpen: false,
        cloudflareAccessEnabled: true,
      }),
    );

    vi.spyOn(globalThis, "fetch").mockImplementation(async () => {
      return {
        type: "opaqueredirect",
        status: 0,
        ok: false,
        headers: new Headers(),
        text: async () => "",
      } as unknown as Response;
    });

    const host = document.createElement("div");
    document.body.appendChild(host);
    app = mount(App, { target: host });

    await waitFor(() => {
      const section = host.querySelector('section[aria-label="Sync status"]');
      expect(section?.textContent).toContain("Session expired");
      expect(section?.querySelector('a[href="/api/auth/reauth"]')).not.toBeNull();
    });
    expect(host.querySelector("h1")?.textContent).toBe("Ready for Home App");
  });

  it("renders conflict disclosure with Retry/Discard, confirms logout with unsynced items, and shows quiet avatar dot + Settings reload for SW updates", async () => {
    localStorage.setItem(
      "home-app:auth:v1",
      JSON.stringify({
        user: DEMO_USER,
        registrationOpen: false,
        cloudflareAccessEnabled: false,
      }),
    );

    const storage = await openOfflineStorage(DEMO_USER.id);
    await storage.putOutbox({
      id: "ob-conflict",
      seq: 1,
      lane: "task:1",
      method: "PATCH",
      path: "/api/tasks/1",
      body: { title: "Updated" },
      label: "Rename task",
      idempotencyKey: "idem-c1",
      status: "conflict",
      httpStatus: 409,
      error: "task was updated elsewhere",
      attempts: 1,
      createdAt: Date.now(),
      updatedAt: Date.now(),
    });

    const applyUpdate = vi.fn();
    let logoutCalled = false;

    vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const req = input instanceof Request ? input : new Request(String(input), init);
      const url = new URL(req.url);
      if (url.pathname === "/api/app") {
        return jsonResp({ registrationOpen: false, cloudflareAccessEnabled: false });
      }
      if (url.pathname === "/api/auth/me") {
        return jsonResp(DEMO_USER);
      }
      if (url.pathname === "/api/tokens") {
        return jsonResp([]);
      }
      if (url.pathname === "/api/push/vapid-public-key") {
        return jsonResp({ enabled: false });
      }
      if (url.pathname === "/api/auth/logout") {
        logoutCalled = true;
        return jsonResp({ logoutUrl: null });
      }
      return jsonResp({ ok: true });
    });

    const host = document.createElement("div");
    document.body.appendChild(host);
    app = mount(App, { target: host });

    await waitFor(() => {
      const section = host.querySelector('section[aria-label="Sync status"]');
      expect(section?.textContent).toContain("1 change needs attention");
      expect(section?.textContent).toContain("Rename task");
      expect(section?.textContent).toContain("task was updated elsewhere");
    });

    // Clicking Sign out with unsynced changes shows confirmation instead of signing out immediately.
    const signOutBtn = Array.from(host.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "Sign out",
    )!;
    signOutBtn.click();
    await waitFor(() => {
      expect(host.textContent).toContain("1 unsynced change on this device");
    });
    expect(logoutCalled).toBe(false);

    // Cancel dismisses confirmation.
    const cancelBtn = Array.from(host.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "Cancel",
    )!;
    cancelBtn.click();
    flushSync();

    // Discard removes the conflicted item and hides the bar (once online & synced).
    const discardBtn = Array.from(host.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "Discard",
    )!;
    discardBtn.click();
    await waitFor(() => {
      expect(host.querySelector('section[aria-label="Sync status"]')).toBeNull();
    });

    // SW update notification stays out of OfflineStatusBar and surfaces a discreet avatar dot + Settings Reload row.
    notifySwUpdateReady(applyUpdate);
    await waitFor(() => {
      expect(host.querySelector('section[aria-label="Sync status"]')).toBeNull();
      const profileBtn = host.querySelector(
        'button[aria-label="Account settings for Alice (update ready)"]',
      ) as HTMLButtonElement | null;
      expect(profileBtn).not.toBeNull();
      expect(profileBtn?.querySelector(".sw-update-dot")).not.toBeNull();
    });

    (
      host.querySelector(
        'button[aria-label="Account settings for Alice (update ready)"]',
      ) as HTMLButtonElement
    ).click();
    await waitFor(() => {
      const reloadBtn = Array.from(host.querySelectorAll("button")).find(
        (b) => b.textContent?.trim() === "Reload",
      );
      expect(reloadBtn).toBeDefined();
      reloadBtn!.click();
    });
    expect(applyUpdate).toHaveBeenCalledTimes(1);
  });

  it("shows a discreet footer reload button on AuthScreen without an alert banner", async () => {
    const applyUpdate = vi.fn();
    vi.spyOn(globalThis, "fetch").mockImplementation(async (input) => {
      const url = new URL(input instanceof Request ? input.url : String(input));
      if (url.pathname === "/api/app") {
        return jsonResp({ registrationOpen: false, cloudflareAccessEnabled: false });
      }
      return jsonResp({ error: "authentication required" }, 401);
    });

    const host = document.createElement("div");
    document.body.appendChild(host);
    app = mount(App, { target: host });

    await waitFor(() => {
      expect(host.querySelector("h1")?.textContent).toBe("Sign in");
    });

    notifySwUpdateReady(applyUpdate);
    await waitFor(() => {
      expect(host.querySelector(".alert-info")).toBeNull();
      const footerReload = Array.from(
        host.querySelectorAll<HTMLButtonElement>("footer button"),
      ).find((b) => b.textContent?.includes("Update ready - reload"));
      expect(footerReload).toBeDefined();
      footerReload!.click();
    });
    expect(applyUpdate).toHaveBeenCalledTimes(1);

    // Populated auth fields veto auto-reload even after blur, and unmounting clears the veto.
    expect(hasSwAutoReloadVeto()).toBe(false);
    const emailInput = host.querySelector("#auth-email") as HTMLInputElement;
    emailInput.value = "alice@example.com";
    emailInput.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
    emailInput.blur();
    expect(hasSwAutoReloadVeto()).toBe(true);

    unmount(app);
    app = undefined;
    expect(hasSwAutoReloadVeto()).toBe(false);
  });

  it("vetoes SW auto-reload while a newly minted one-time API token is displayed in Settings", async () => {
    localStorage.setItem(
      "home-app:auth:v1",
      JSON.stringify({
        user: DEMO_USER,
        registrationOpen: false,
        cloudflareAccessEnabled: false,
      }),
    );

    vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const req = input instanceof Request ? input : new Request(String(input), init);
      const url = new URL(req.url);
      if (url.pathname === "/api/app") {
        return jsonResp({ registrationOpen: false, cloudflareAccessEnabled: false });
      }
      if (url.pathname === "/api/auth/me") {
        return jsonResp(DEMO_USER);
      }
      if (url.pathname === "/api/push/vapid-public-key") {
        return jsonResp({ enabled: false });
      }
      if (url.pathname === "/api/tokens" && req.method === "GET") {
        return jsonResp([]);
      }
      if (url.pathname === "/api/tokens" && req.method === "POST") {
        return jsonResp(
          {
            id: "tok-1",
            name: "laptop-mcp",
            last4: "abcd",
            token: "pat_1234_secretabcd",
            createdAt: "2026-04-20T00:00:00Z",
          },
          201,
        );
      }
      return jsonResp({ ok: true });
    });

    const host = document.createElement("div");
    document.body.appendChild(host);
    app = mount(App, { target: host });

    await waitFor(() => {
      expect(host.querySelector('button[aria-label="Account settings for Alice"]')).not.toBeNull();
    });
    (
      host.querySelector('button[aria-label="Account settings for Alice"]') as HTMLButtonElement
    ).click();

    let nameInput!: HTMLInputElement;
    await waitFor(() => {
      nameInput = host.querySelector("#new-token-name") as HTMLInputElement;
      expect(nameInput).not.toBeNull();
    });
    expect(hasSwAutoReloadVeto()).toBe(false);

    nameInput.value = "laptop-mcp";
    nameInput.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
    expect(hasSwAutoReloadVeto()).toBe(true);

    const form = nameInput.closest("form")!;
    form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    await waitFor(() => {
      expect(host.textContent).toContain("pat_1234_secretabcd");
    });
    // Even after the input clears and focus moves away, the one-time token still vetoes auto-reload.
    nameInput.blur();
    expect(hasSwAutoReloadVeto()).toBe(true);

    // Leaving Settings unmounts SettingsView and clears its veto.
    const backBtn = Array.from(host.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "Back",
    )!;
    backBtn.click();
    flushSync();
    expect(hasSwAutoReloadVeto()).toBe(false);
  });

  it("gates outbox replay until /api/auth/me confirms the matching user", async () => {
    localStorage.setItem(
      "home-app:auth:v1",
      JSON.stringify({
        user: DEMO_USER,
        registrationOpen: false,
        cloudflareAccessEnabled: false,
      }),
    );

    const storage = await openOfflineStorage(DEMO_USER.id);
    await storage.appendOutbox({
      id: "ob-gated",
      lane: "task:1",
      method: "POST",
      path: "/api/items",
      body: { title: "Wait for verify" },
      label: "Create item",
      idempotencyKey: "idem-gated",
      status: "pending",
      attempts: 0,
      createdAt: Date.now(),
      updatedAt: Date.now(),
    });
    storage.close();

    let resolveMe!: (resp: Response) => void;
    const itemPosts: string[] = [];

    vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const req = input instanceof Request ? input : new Request(String(input), init);
      const url = new URL(req.url);
      if (url.pathname === "/api/app") {
        return jsonResp({ registrationOpen: false, cloudflareAccessEnabled: false });
      }
      if (url.pathname === "/api/auth/me") {
        return new Promise<Response>((resolve) => {
          resolveMe = resolve;
        });
      }
      if (url.pathname === "/api/items") {
        itemPosts.push(req.headers.get("X-Expected-User-Id") ?? "");
        return jsonResp({ ok: true }, 201);
      }
      return jsonResp({ ok: true });
    });

    const host = document.createElement("div");
    document.body.appendChild(host);
    app = mount(App, { target: host });

    // Wait a beat while /api/auth/me is unresolved: queued mutation MUST NOT fire yet.
    await new Promise((r) => setTimeout(r, 40));
    expect(itemPosts).toEqual([]);

    // Once /api/auth/me confirms DEMO_USER, replay proceeds with X-Expected-User-Id.
    resolveMe(jsonResp(DEMO_USER));
    await waitFor(() => {
      expect(itemPosts).toEqual([DEMO_USER.id]);
    });
  });

  it("revalidates session when clicking Sync now after a failed cold-launch /api/auth/me", async () => {
    localStorage.setItem(
      "home-app:auth:v1",
      JSON.stringify({
        user: DEMO_USER,
        registrationOpen: false,
        cloudflareAccessEnabled: false,
      }),
    );

    const storage = await openOfflineStorage(DEMO_USER.id);
    await storage.appendOutbox({
      id: "ob-revalidate",
      lane: "task:1",
      method: "POST",
      path: "/api/items",
      body: { title: "Revalidate then sync" },
      label: "Create item",
      idempotencyKey: "idem-revalidate",
      status: "pending",
      attempts: 0,
      createdAt: Date.now(),
      updatedAt: Date.now(),
    });
    storage.close();

    let meAttempts = 0;
    const itemPosts: string[] = [];

    vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const req = input instanceof Request ? input : new Request(String(input), init);
      const url = new URL(req.url);
      if (url.pathname === "/api/app") {
        return jsonResp({ registrationOpen: false, cloudflareAccessEnabled: false });
      }
      if (url.pathname === "/api/auth/me") {
        meAttempts += 1;
        if (meAttempts === 1) {
          return jsonResp({ error: "temporary outage" }, 503);
        }
        return jsonResp(DEMO_USER);
      }
      if (url.pathname === "/api/items") {
        itemPosts.push(req.headers.get("Idempotency-Key") ?? "");
        return jsonResp({ ok: true }, 201);
      }
      return jsonResp({ ok: true });
    });

    const host = document.createElement("div");
    document.body.appendChild(host);
    app = mount(App, { target: host });

    let syncNowBtn: HTMLButtonElement | undefined;
    await waitFor(() => {
      expect(meAttempts).toBe(1);
      syncNowBtn = Array.from(host.querySelectorAll("button")).find(
        (b) => b.textContent?.trim() === "Sync now",
      );
      expect(syncNowBtn).toBeDefined();
    });
    expect(itemPosts).toEqual([]);

    syncNowBtn!.click();
    await waitFor(() => {
      expect(meAttempts).toBe(2);
      expect(itemPosts).toEqual(["idem-revalidate"]);
    });
  });

  it("guards Sign in again navigation when unsynced changes live only in memory storage", async () => {
    localStorage.setItem(
      "home-app:auth:v1",
      JSON.stringify({
        user: DEMO_USER,
        registrationOpen: false,
        cloudflareAccessEnabled: true,
      }),
    );

    const { MemoryOfflineStorage } = await import("../lib/offline/storage");
    const mem = new MemoryOfflineStorage(DEMO_USER.id, true);
    await mem.appendOutbox({
      id: "mem-reauth-1",
      lane: "global",
      method: "POST",
      path: "/api/items",
      label: "In memory",
      idempotencyKey: "k-reauth-1",
      status: "pending",
      attempts: 0,
      createdAt: Date.now(),
      updatedAt: Date.now(),
    });

    vi.spyOn(globalThis, "fetch").mockResolvedValue({
      type: "opaqueredirect",
      status: 0,
      ok: false,
      headers: new Headers(),
      text: async () => "",
    } as unknown as Response);

    const confirmSpy = vi.spyOn(window, "confirm").mockReturnValue(false);

    const host = document.createElement("div");
    document.body.appendChild(host);
    app = mount(App, { target: host });

    let reauthLink: HTMLAnchorElement | null = null;
    await waitFor(() => {
      reauthLink = host.querySelector('a[href="/api/auth/reauth"]');
      expect(reauthLink).not.toBeNull();
    });

    const clickEv = new MouseEvent("click", { bubbles: true, cancelable: true });
    reauthLink!.dispatchEvent(clickEv);
    expect(confirmSpy).toHaveBeenCalledTimes(1);
    expect(clickEv.defaultPrevented).toBe(true);
  });

  it("clones synced responses so multiple onItemSynced subscribers can each read JSON", async () => {
    vi.spyOn(globalThis, "fetch").mockResolvedValue(jsonResp({ saved: 42 }, 201));

    const resultsA: unknown[] = [];
    const resultsB: unknown[] = [];
    let store!: OfflineStore;

    const host = document.createElement("div");
    document.body.appendChild(host);
    app = mount(ProviderHarness, {
      target: host,
      props: {
        provider: "offline",
        userId: "clone-user",
        verified: true,
        onOffline: (offline: OfflineStore) => {
          store = offline;
          offline.onItemSynced((_item, resp) => {
            void resp.json().then((data) => resultsA.push(data));
          });
          offline.onItemSynced((_item, resp) => {
            void resp.json().then((data) => resultsB.push(data));
          });
        },
      },
    });

    await store.enqueue({ method: "POST", path: "/api/items", label: "Create" });
    await waitFor(() => {
      expect(resultsA).toEqual([{ saved: 42 }]);
      expect(resultsB).toEqual([{ saved: 42 }]);
    });
  });

  it("normalizes legacy auth snapshots missing timezone to UTC offline without logging the user out", async () => {
    localStorage.setItem(
      "home-app:auth:v1",
      JSON.stringify({
        user: {
          id: DEMO_USER.id,
          email: DEMO_USER.email,
          name: DEMO_USER.name,
          createdAt: DEMO_USER.createdAt,
        },
        registrationOpen: false,
        cloudflareAccessEnabled: false,
      }),
    );

    vi.spyOn(globalThis, "fetch").mockRejectedValue(new TypeError("Failed to fetch"));

    const host = document.createElement("div");
    document.body.appendChild(host);
    app = mount(App, { target: host });
    flushSync();

    expect(host.querySelector("h1")?.textContent).toBe("Ready for Home App");

    (
      host.querySelector(
        'button[aria-label="Account settings for Alice"]',
      ) as HTMLButtonElement
    ).click();
    await waitFor(() => {
      const select = host.querySelector("#account-timezone") as HTMLSelectElement | null;
      expect(select).not.toBeNull();
      expect(select?.value).toBe("UTC");
    });
  });

  it("handles 401 and Cloudflare Access redirect on PATCH /api/auth/me while preserving queued outbox items", async () => {
    localStorage.setItem(
      "home-app:auth:v1",
      JSON.stringify({
        user: DEMO_USER,
        registrationOpen: false,
        cloudflareAccessEnabled: true,
      }),
    );

    const storage = await openOfflineStorage(DEMO_USER.id);
    await storage.putOutbox({
      id: "ob-tz-preserve",
      seq: 1,
      lane: "global",
      method: "POST",
      path: "/api/items",
      body: { title: "Keep me" },
      label: "Create item",
      idempotencyKey: "idem-tz-preserve",
      status: "pending",
      attempts: 0,
      createdAt: Date.now(),
      updatedAt: Date.now(),
    });

    let patchMode: "cf" | "401" = "cf";
    vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const req = input instanceof Request ? input : new Request(String(input), init);
      const url = new URL(req.url);
      if (url.pathname === "/api/app") {
        return jsonResp({ registrationOpen: false, cloudflareAccessEnabled: true });
      }
      if (url.pathname === "/api/auth/me" && req.method === "GET") {
        return jsonResp(DEMO_USER);
      }
      if (url.pathname === "/api/tokens") {
        return jsonResp([]);
      }
      if (url.pathname === "/api/auth/me" && req.method === "PATCH") {
        if (patchMode === "cf") {
          return {
            type: "opaqueredirect",
            status: 0,
            ok: false,
            headers: new Headers(),
            text: async () => "",
          } as unknown as Response;
        }
        return jsonResp({ error: "authentication required" }, 401);
      }
      return jsonResp({ ok: true });
    });

    const host = document.createElement("div");
    document.body.appendChild(host);
    app = mount(App, { target: host });

    await waitFor(() => {
      expect(
        host.querySelector('button[aria-label="Account settings for Alice"]'),
      ).not.toBeNull();
    });
    (
      host.querySelector(
        'button[aria-label="Account settings for Alice"]',
      ) as HTMLButtonElement
    ).click();

    let select!: HTMLSelectElement;
    await waitFor(() => {
      select = host.querySelector("#account-timezone") as HTMLSelectElement;
      expect(select).not.toBeNull();
    });

    // Cloudflare Access redirect on PATCH flags cfAccessExpired without dropping user or outbox.
    select.value = "America/Los_Angeles";
    select.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();

    await waitFor(() => {
      expect(host.querySelector('a[href="/api/auth/reauth"]')).not.toBeNull();
      expect(select.value).toBe("UTC");
    });
    expect(await storage.listOutbox()).toHaveLength(1);

    // Real 401 on PATCH clears auth while preserving queued outbox.
    patchMode = "401";
    select.value = "Europe/Paris";
    select.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();

    await waitFor(() => {
      expect(host.querySelector("h1")?.textContent).toBe("Sign in");
    });
    expect(await storage.listOutbox()).toHaveLength(1);
  });

  it("keeps committed-uncached outbox item pending if onReconcileUncached is removed after init", async () => {
    vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(null, {
        status: 201,
        headers: {
          "idempotency-replayed": "true",
          "idempotency-committed-uncached": "true",
        },
      }),
    );

    let reconcile: (() => Promise<void>) | undefined = async () => {};
    const store = createOfflineStore({
      getOnReconcileUncached: () => reconcile,
    });
    const cleanup = store.attachListeners();
    try {
      store.setAuthState(true, false);
      store.startForUser("reconcile-removed-user");
      await waitFor(() => {
        expect(store.ready()).toBe(true);
      });

      reconcile = undefined;
      await store.enqueue({ method: "POST", path: "/api/items", label: "Create" });
      await store.flush();

      expect(store.items()).toHaveLength(1);
      expect(store.items()[0]?.status).toBe("pending");
      expect(store.items()[0]?.attempts).toBe(1);
    } finally {
      cleanup();
    }
  });
});
