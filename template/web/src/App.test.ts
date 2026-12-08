import { flushSync, mount, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import themeScript from "../public/theme.js?raw";
import App from "./App.svelte";
import type { ApiToken, User } from "./lib/api/client";
import type { AuthStore } from "./lib/auth.svelte";
import ProviderHarness from "./test/ProviderHarness.svelte";

function jsonResponse(body: unknown, status = 200): Response {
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

function setInputValue(input: HTMLInputElement, value: string) {
  input.value = value;
  input.dispatchEvent(new Event("input", { bubbles: true }));
  flushSync();
}

describe("Home App SPA foundation", () => {
  let currentUser: User | null;
  let registrationOpen: boolean;
  let cloudflareAccessEnabled: boolean;
  let forwardAuthEnabled: boolean;
  let uploadsEnabled: boolean;
  let pushVapidEnabled: boolean;
  let pushVapidPublicKey: string | null;
  let failPushVapid: boolean;
  let pushSubscriptions: Array<{ endpoint: string; createdAt: string }>;
  let pushTestCalls: number;
  let simulateEdgeRedirect: boolean;
  let logoutUrl: string | null;
  let tokens: ApiToken[];
  let tokenLoads: number;
  let tokenCreateSeq: number;
  let failAppBootstrap: boolean;
  let failLoginNetwork: boolean;
  let failTokenLoad: boolean;
  let pendingTokenLoad: ((res: Response) => void) | null;
  let dropCreatedTokenResponse: boolean;
  let failLogoutStatus: boolean;
  let profileUpdateSeq: number;
  let pendingGetMe: ((res: Response) => void) | null;
  let holdNextGetMe: boolean;
  let patchMePayloads: Array<{
    timezone?: string | null;
    name?: string | null;
    expectedUpdatedAt?: string | null;
  }>;
  let patchMeHandler:
    | ((body: {
        timezone?: string | null;
        name?: string | null;
        expectedUpdatedAt?: string | null;
      }) => Response | Promise<Response>)
    | null;
  let app: Record<string, unknown> | undefined;

  function unmountApp() {
    if (app) {
      unmount(app);
      app = undefined;
    }
  }

  beforeEach(() => {
    currentUser = null;
    registrationOpen = true;
    cloudflareAccessEnabled = false;
    forwardAuthEnabled = false;
    uploadsEnabled = false;
    pushVapidEnabled = false;
    pushVapidPublicKey = null;
    failPushVapid = false;
    pushSubscriptions = [];
    pushTestCalls = 0;
    simulateEdgeRedirect = false;
    logoutUrl = null;
    tokens = [];
    tokenLoads = 0;
    tokenCreateSeq = 0;
    failAppBootstrap = false;
    failLoginNetwork = false;
    failTokenLoad = false;
    pendingTokenLoad = null;
    dropCreatedTokenResponse = false;
    failLogoutStatus = false;
    profileUpdateSeq = 0;
    pendingGetMe = null;
    holdNextGetMe = false;
    patchMePayloads = [];
    patchMeHandler = null;

    let currentTheme: "system" | "light" | "dark" = "system";
    window.appTheme = {
      choices: [
        { value: "system", label: "System" },
        { value: "light", label: "Light" },
        { value: "dark", label: "Dark" },
      ],
      get: () => currentTheme,
      set: (val) => {
        currentTheme = val;
        if (val === "system") {
          document.documentElement.removeAttribute("data-theme");
        } else {
          document.documentElement.dataset.theme = val;
        }
      },
    };

    vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const req = input instanceof Request ? input : new Request(String(input), init);
      const url = new URL(req.url);
      const method = req.method.toUpperCase();

      if (url.pathname === "/api/app" && method === "GET") {
        if (failAppBootstrap) {
          throw new TypeError("Failed to fetch");
        }
        if (simulateEdgeRedirect) {
          return new Response(null, { status: 302, headers: { Location: "/oauth2/start" } });
        }
        return jsonResponse({
          registrationOpen,
          cloudflareAccessEnabled,
          forwardAuthEnabled,
          uploadsEnabled,
        });
      }

      if (url.pathname === "/api/auth/me" && method === "GET") {
        if (holdNextGetMe) {
          holdNextGetMe = false;
          return new Promise<Response>((resolve) => {
            pendingGetMe = resolve;
          });
        }
        if (simulateEdgeRedirect) {
          return new Response(null, { status: 302, headers: { Location: "/oauth2/start" } });
        }
        if (!currentUser) {
          return jsonResponse({ error: "authentication required" }, 401);
        }
        return jsonResponse(currentUser);
      }

      if (url.pathname === "/api/auth/me" && method === "PATCH") {
        const body = (await req.json()) as {
          timezone?: string | null;
          name?: string | null;
          expectedUpdatedAt?: string | null;
        };
        patchMePayloads.push(body);
        if (patchMeHandler) {
          return await patchMeHandler(body);
        }
        if (!currentUser) {
          return jsonResponse({ error: "authentication required" }, 401);
        }
        if (body.expectedUpdatedAt && currentUser.updatedAt !== body.expectedUpdatedAt) {
          return jsonResponse(
            { error: "profile was updated elsewhere; refresh and try again" },
            409,
          );
        }
        profileUpdateSeq += 1;
        currentUser = {
          ...currentUser,
          timezone: body.timezone ?? currentUser.timezone,
          name: body.name ?? currentUser.name,
          updatedAt: `2026-04-20T00:00:00.${String(profileUpdateSeq).padStart(6, "0")}Z`,
        };
        return jsonResponse(currentUser);
      }

      if (url.pathname === "/api/auth/login" && method === "POST") {
        if (failLoginNetwork) {
          throw new TypeError("Failed to fetch");
        }
        const body = (await req.json()) as { email: string; password: string };
        if (body.password !== "correct-horse-battery") {
          return jsonResponse({ error: "invalid email or password" }, 401);
        }
        currentUser = {
          id: "00000000-0000-0000-0000-000000000001",
          email: body.email.toLowerCase(),
          name: "Alice",
          timezone: "UTC",
          createdAt: "2026-04-20T00:00:00Z",
          updatedAt: "2026-04-20T00:00:00.000000Z",
        };
        return jsonResponse(currentUser);
      }

      if (url.pathname === "/api/auth/register" && method === "POST") {
        const body = (await req.json()) as {
          email: string;
          password: string;
          name?: string | null;
        };
        currentUser = {
          id: "00000000-0000-0000-0000-000000000002",
          email: body.email.toLowerCase(),
          name: body.name ?? "",
          timezone: "UTC",
          createdAt: "2026-04-20T00:00:00Z",
          updatedAt: "2026-04-20T00:00:00.000000Z",
        };
        return jsonResponse(currentUser, 201);
      }

      if (url.pathname === "/api/auth/logout" && method === "POST") {
        if (failLogoutStatus) {
          return jsonResponse({ error: "session store unavailable" }, 500);
        }
        currentUser = null;
        return jsonResponse({ logoutUrl });
      }

      if (url.pathname === "/api/tokens" && method === "GET") {
        tokenLoads += 1;
        if (pendingTokenLoad) {
          const resolver = pendingTokenLoad;
          pendingTokenLoad = null;
          return new Promise<Response>((resolve) => {
            pendingTokenLoad = resolve;
            void resolver;
          });
        }
        if (failTokenLoad) {
          return jsonResponse({ error: "database unavailable" }, 500);
        }
        return jsonResponse(tokens);
      }

      if (url.pathname === "/api/tokens" && method === "POST") {
        const body = (await req.json()) as { name: string };
        const suffix = String(99 + tokenCreateSeq).padStart(12, "0");
        tokenCreateSeq += 1;
        const id = `00000000-0000-0000-0000-${suffix}`;
        const created = {
          id,
          name: body.name,
          last4: "a1b2",
          createdAt: "2026-04-20T00:00:00Z",
          token: `pat_${id}_secret_a1b2`,
        };
        tokens = [
          {
            id: created.id,
            name: created.name,
            last4: created.last4,
            createdAt: created.createdAt,
            lastUsedAt: null,
          },
          ...tokens,
        ];
        if (dropCreatedTokenResponse) {
          throw new TypeError("Failed to fetch");
        }
        return jsonResponse(created, 201);
      }

      if (url.pathname.startsWith("/api/tokens/") && method === "DELETE") {
        const id = url.pathname.slice("/api/tokens/".length);
        tokens = tokens.filter((item) => item.id !== id);
        return new Response(null, { status: 204 });
      }

      if (url.pathname === "/api/push/vapid-public-key" && method === "GET") {
        if (failPushVapid) {
          throw new TypeError("Failed to fetch");
        }
        return jsonResponse({
          enabled: pushVapidEnabled,
          publicKey: pushVapidEnabled ? pushVapidPublicKey : null,
        });
      }

      if (url.pathname === "/api/push/subscriptions" && method === "GET") {
        return jsonResponse(pushSubscriptions);
      }

      if (url.pathname === "/api/push/subscribe" && method === "POST") {
        const body = (await req.json()) as { endpoint: string };
        pushSubscriptions = [
          { endpoint: body.endpoint, createdAt: "2026-12-06T00:00:00Z" },
          ...pushSubscriptions.filter((item) => item.endpoint !== body.endpoint),
        ];
        return new Response(null, { status: 204 });
      }

      if (url.pathname === "/api/push/unsubscribe" && method === "POST") {
        const body = (await req.json()) as { endpoint: string };
        pushSubscriptions = pushSubscriptions.filter(
          (item) => item.endpoint !== body.endpoint,
        );
        return new Response(null, { status: 204 });
      }

      if (url.pathname === "/api/push/test" && method === "POST") {
        pushTestCalls += 1;
        return jsonResponse({ sent: 1, failed: 0, removed: 0 });
      }

      return jsonResponse({ error: `unhandled ${method} ${url.pathname}` }, 404);
    });
  });

  afterEach(() => {
    unmountApp();
    vi.restoreAllMocks();
  });

  it("registers an account and lands in the app shell", async () => {
    const host = document.createElement("div");
    document.body.appendChild(host);
    app = mount(App, { target: host });

    await waitFor(() => {
      expect(host.querySelector("h1")?.textContent).toBe("Sign in");
    });

    const toggle = Array.from(host.querySelectorAll("button")).find((btn) =>
      btn.textContent?.includes("Need an account? Create one"),
    );
    expect(toggle).toBeDefined();
    toggle!.click();
    flushSync();

    expect(host.querySelector("h1")?.textContent).toBe("Create account");

    setInputValue(host.querySelector("#auth-name") as HTMLInputElement, "Bob");
    setInputValue(
      host.querySelector("#auth-email") as HTMLInputElement,
      "bob@example.com",
    );
    setInputValue(
      host.querySelector("#auth-password") as HTMLInputElement,
      "very-strong-passphrase",
    );

    host
      .querySelector("form")!
      .dispatchEvent(new SubmitEvent("submit", { bubbles: true, cancelable: true }));

    await waitFor(() => {
      expect(host.querySelector("h1")?.textContent).toBe(
        "Ready for Home App",
      );
      expect(host.textContent).toContain("Signed in as Bob");
    });
  });

  it("shows inline alert when sign-in credentials are rejected", async () => {
    const host = document.createElement("div");
    document.body.appendChild(host);
    app = mount(App, { target: host });

    await waitFor(() => {
      expect(host.querySelector("h1")?.textContent).toBe("Sign in");
    });

    setInputValue(
      host.querySelector("#auth-email") as HTMLInputElement,
      "alice@example.com",
    );
    setInputValue(
      host.querySelector("#auth-password") as HTMLInputElement,
      "wrong-password",
    );

    host
      .querySelector("form")!
      .dispatchEvent(new SubmitEvent("submit", { bubbles: true, cancelable: true }));

    await waitFor(() => {
      const alert = host.querySelector('[role="alert"]');
      expect(alert?.textContent?.trim()).toBe("invalid email or password");
    });
  });

  it("opens AI & API access on the settings page from the user profile, supports mint/revoke, theme switch, and sign-out", async () => {
    currentUser = {
      id: "00000000-0000-0000-0000-000000000001",
      email: "alice@example.com",
      name: "Alice",
      timezone: "UTC",
      createdAt: "2026-04-20T00:00:00Z",
      updatedAt: "2026-04-20T00:00:00.000000Z",
    };

    const host = document.createElement("div");
    document.body.appendChild(host);
    app = mount(App, { target: host });

    await waitFor(() => {
      expect(host.querySelector("h1")?.textContent).toBe(
        "Ready for Home App",
      );
    });

    // Tokens stay off the primary view and are not fetched until Settings opens.
    expect(tokenLoads).toBe(0);
    expect(host.textContent).not.toContain("AI & API access");

    const themeSelect = host.querySelector(
      'select[aria-label="Color theme"]',
    ) as HTMLSelectElement;
    themeSelect.value = "dark";
    themeSelect.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    expect(document.documentElement.dataset.theme).toBe("dark");

    themeSelect.value = "light";
    themeSelect.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    expect(document.documentElement.dataset.theme).toBe("light");

    themeSelect.value = "system";
    themeSelect.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    expect(document.documentElement.hasAttribute("data-theme")).toBe(false);

    const profileBtn = host.querySelector(
      'button[aria-label="Account settings for Alice"]',
    ) as HTMLButtonElement;
    profileBtn.click();

    await waitFor(() => {
      const heading = host.querySelector("h1");
      expect(heading?.textContent).toBe("Settings");
      expect(document.activeElement).toBe(heading);
      expect(host.textContent).toContain("alice@example.com");
      expect(host.textContent).toContain("AI & API access");
      expect(tokenLoads).toBe(1);
    });

    setInputValue(
      host.querySelector("#new-token-name") as HTMLInputElement,
      "home-app-mcp",
    );
    host
      .querySelector("form")!
      .dispatchEvent(new SubmitEvent("submit", { bubbles: true, cancelable: true }));

    await waitFor(() => {
      expect(host.textContent).toContain(
        "pat_00000000-0000-0000-0000-000000000099_secret_a1b2",
      );
      expect(host.querySelector(".token-name")?.textContent).toBe(
        "home-app-mcp",
      );
    });

    // Without navigator.clipboard (plain HTTP LAN), no dead Copy button renders.
    expect(
      Array.from(host.querySelectorAll("button")).find(
        (btn) => btn.textContent?.trim() === "Copy",
      ),
    ).toBeUndefined();

    // Leaving and re-entering Settings restores focus and clears the shown-once secret.
    const backBtn = Array.from(host.querySelectorAll("button")).find(
      (btn) => btn.textContent?.trim() === "Back",
    );
    backBtn!.click();
    await waitFor(() => {
      expect(host.querySelector("h1")?.textContent).toBe(
        "Ready for Home App",
      );
      expect(document.activeElement).toBe(profileBtn);
    });

    // With clipboard support, Copy succeeds or surfaces manual-copy guidance on rejection.
    const originalClipboard = navigator.clipboard;
    const writeText = vi
      .fn()
      .mockRejectedValueOnce(new Error("permission denied"))
      .mockResolvedValueOnce(undefined);
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: { writeText },
    });
    try {
      profileBtn.click();
      await waitFor(() => {
        expect(host.querySelector("h1")?.textContent).toBe("Settings");
        expect(host.querySelector(".token-name")?.textContent).toBe(
          "home-app-mcp",
        );
      });
      expect(host.textContent).not.toContain(
        "pat_00000000-0000-0000-0000-000000000099_secret_a1b2",
      );

      setInputValue(
        host.querySelector("#new-token-name") as HTMLInputElement,
        "clipboard-check",
      );
      host
        .querySelector("form")!
        .dispatchEvent(new SubmitEvent("submit", { bubbles: true, cancelable: true }));

      await waitFor(() => {
        expect(
          Array.from(host.querySelectorAll("button")).find(
            (btn) => btn.textContent?.trim() === "Copy",
          ),
        ).toBeDefined();
      });

      const copyBtn = Array.from(host.querySelectorAll("button")).find(
        (btn) => btn.textContent?.trim() === "Copy",
      )!;
      copyBtn.click();
      await waitFor(() => {
        expect(host.textContent).toContain(
          "Copy failed - select and copy the token manually.",
        );
      });

      copyBtn.click();
      await waitFor(() => {
        expect(copyBtn.textContent?.trim()).toBe("Copied");
      });
    } finally {
      Object.defineProperty(navigator, "clipboard", {
        configurable: true,
        value: originalClipboard,
      });
    }

    const revokeBtns = Array.from(host.querySelectorAll("button")).filter(
      (btn) => btn.textContent?.trim() === "Revoke",
    );
    for (const btn of revokeBtns) {
      btn.click();
    }

    await waitFor(() => {
      expect(host.querySelector(".token-name")).toBeNull();
    });
    expect(
      host.querySelector('[role="status"][aria-live="polite"]'),
    ).not.toBeNull();
    expect(
      Array.from(host.querySelectorAll("button")).find(
        (btn) => btn.textContent?.trim() === "Undo",
      ),
    ).toBeUndefined();
    expect(host.querySelector(".toast")).toBeNull();

    const signOutBtn = Array.from(host.querySelectorAll("button")).find(
      (btn) => btn.textContent?.trim() === "Sign out",
    );
    signOutBtn!.click();

    await waitFor(() => {
      expect(host.querySelector("h1")?.textContent).toBe("Sign in");
    });
    expect(host.querySelector('[role="status"][aria-live="polite"]')).toBeNull();
  });

  it("handles network failures on sign-in, token load, and sign-out without corrupting UI state", async () => {
    failLoginNetwork = true;
    failTokenLoad = true;
    failLogoutStatus = true;

    const host = document.createElement("div");
    document.body.appendChild(host);
    app = mount(App, { target: host });

    await waitFor(() => {
      expect(host.querySelector("h1")?.textContent).toBe("Sign in");
    });

    setInputValue(
      host.querySelector("#auth-email") as HTMLInputElement,
      "alice@example.com",
    );
    setInputValue(
      host.querySelector("#auth-password") as HTMLInputElement,
      "correct-horse-battery",
    );
    host
      .querySelector("form")!
      .dispatchEvent(new SubmitEvent("submit", { bubbles: true, cancelable: true }));

    await waitFor(() => {
      expect(host.querySelector('[role="alert"]')?.textContent).toContain(
        "Could not reach the server",
      );
      expect(
        (host.querySelector('button[type="submit"]') as HTMLButtonElement).disabled,
      ).toBe(false);
    });

    failLoginNetwork = false;
    host
      .querySelector("form")!
      .dispatchEvent(new SubmitEvent("submit", { bubbles: true, cancelable: true }));

    await waitFor(() => {
      expect(host.querySelector("h1")?.textContent).toBe(
        "Ready for Home App",
      );
    });

    const profileBtn = host.querySelector(
      'button[aria-label="Account settings for Alice"]',
    ) as HTMLButtonElement;
    profileBtn.click();

    await waitFor(() => {
      expect(host.textContent).toContain("database unavailable");
    });
    expect(host.textContent).not.toContain(
      "No personal access tokens minted for this account yet.",
    );

    // Recover from a failed load and a committed mint whose response dropped via Refresh.
    failTokenLoad = false;
    const refreshBtn = () =>
      Array.from(host.querySelectorAll("button")).find(
        (btn) => btn.textContent?.trim() === "Refresh",
      )!;
    refreshBtn().click();
    await waitFor(() => {
      expect(host.textContent).toContain(
        "No personal access tokens minted for this account yet.",
      );
    });

    dropCreatedTokenResponse = true;
    setInputValue(
      host.querySelector("#new-token-name") as HTMLInputElement,
      "dropped-response-token",
    );
    host
      .querySelector("form")!
      .dispatchEvent(new SubmitEvent("submit", { bubbles: true, cancelable: true }));
    await waitFor(() => {
      expect(host.textContent).toContain("Refresh tokens to check existing tokens");
    });

    refreshBtn().click();
    await waitFor(() => {
      expect(host.querySelector(".token-name")?.textContent).toBe(
        "dropped-response-token",
      );
    });

    const signOutBtn = Array.from(host.querySelectorAll("button")).find(
      (btn) => btn.textContent?.trim() === "Sign out",
    );
    signOutBtn!.click();

    await waitFor(() => {
      expect(host.textContent).toContain("session store unavailable");
      expect(host.querySelector("h1")?.textContent).toBe("Settings");
    });
  });

  it("preserves authenticated user if /api/app fails and ignores stale token-list responses", async () => {
    failAppBootstrap = true;
    currentUser = {
      id: "00000000-0000-0000-0000-000000000001",
      email: "alice@example.com",
      name: "Alice",
      timezone: "UTC",
      createdAt: "2026-04-20T00:00:00Z",
      updatedAt: "2026-04-20T00:00:00.000000Z",
    };
    const initialToken: ApiToken = {
      id: "00000000-0000-0000-0000-000000000077",
      name: "old-token",
      last4: "7777",
      createdAt: "2026-04-20T00:00:00Z",
      lastUsedAt: null,
    };
    tokens = [initialToken];

    const host = document.createElement("div");
    document.body.appendChild(host);
    app = mount(App, { target: host });

    await waitFor(() => {
      expect(host.querySelector("h1")?.textContent).toBe(
        "Ready for Home App",
      );
      expect(host.textContent).toContain("Signed in as Alice");
    });

    const profileBtn = host.querySelector(
      'button[aria-label="Account settings for Alice"]',
    ) as HTMLButtonElement;
    profileBtn.click();
    await waitFor(() => {
      expect(host.querySelector(".token-name")?.textContent).toBe("old-token");
    });

    const refreshBtn = () =>
      Array.from(host.querySelectorAll("button")).find(
        (btn) => btn.textContent?.trim() === "Refresh",
      )!;

    // Start a slow refresh, then revoke before that stale GET resolves.
    pendingTokenLoad = () => {};
    refreshBtn().click();

    const resolveStaleGet = pendingTokenLoad!;
    pendingTokenLoad = null;

    const revokeBtn = Array.from(host.querySelectorAll("button")).find(
      (btn) => btn.textContent?.trim() === "Revoke",
    );
    revokeBtn!.click();
    await waitFor(() => {
      expect(host.querySelector(".token-name")).toBeNull();
    });

    resolveStaleGet(jsonResponse([initialToken]));
    await new Promise((resolve) => setTimeout(resolve, 30));
    flushSync();
    expect(host.querySelector(".token-name")).toBeNull();

    // Seed another old token, hold the post-mint GET open, and revoke the old
    // token before that GET settles; the newly minted token must stay visible.
    tokens = [initialToken];
    refreshBtn().click();
    await waitFor(() => {
      expect(host.querySelector(".token-name")?.textContent).toBe("old-token");
    });

    pendingTokenLoad = () => {};
    setInputValue(
      host.querySelector("#new-token-name") as HTMLInputElement,
      "fresh-token",
    );
    host
      .querySelector("form")!
      .dispatchEvent(new SubmitEvent("submit", { bubbles: true, cancelable: true }));

    await waitFor(() => {
      const names = Array.from(host.querySelectorAll(".token-name")).map(
        (el) => el.textContent,
      );
      expect(names).toEqual(["fresh-token", "old-token"]);
    });

    const resolvePostMintGet = pendingTokenLoad!;
    pendingTokenLoad = null;

    const oldRow = Array.from(host.querySelectorAll(".token-item")).find((el) =>
      el.textContent?.includes("old-token"),
    )!;
    (oldRow.querySelector("button") as HTMLButtonElement).click();

    await waitFor(() => {
      const names = Array.from(host.querySelectorAll(".token-name")).map(
        (el) => el.textContent,
      );
      expect(names).toEqual(["fresh-token"]);
    });

    resolvePostMintGet(jsonResponse(tokens));
    await new Promise((resolve) => setTimeout(resolve, 30));
    flushSync();
    expect(
      Array.from(host.querySelectorAll(".token-name")).map((el) => el.textContent),
    ).toEqual(["fresh-token"]);
  });

  it("shows Cloudflare Access login link when enabled and redirects to logoutUrl on sign-out", async () => {
    cloudflareAccessEnabled = true;

    const host = document.createElement("div");
    document.body.appendChild(host);
    app = mount(App, { target: host });

    await waitFor(() => {
      const link = host.querySelector(
        'a[href="/cdn-cgi/access/login"]',
      ) as HTMLAnchorElement | null;
      expect(link?.textContent?.trim()).toBe("Sign in with Cloudflare Access");
    });

    unmountApp();
    host.remove();

    currentUser = {
      id: "00000000-0000-0000-0000-000000000003",
      email: "cf@example.com",
      name: "cf",
      timezone: "UTC",
      createdAt: "2026-04-20T00:00:00Z",
      updatedAt: "2026-04-20T00:00:00.000000Z",
    };
    logoutUrl = "/cdn-cgi/access/logout";
    const assignSpy = vi.fn();
    const originalLocation = window.location;
    Object.defineProperty(window, "location", {
      configurable: true,
      value: { ...originalLocation, assign: assignSpy },
    });

    try {
      const host2 = document.createElement("div");
      document.body.appendChild(host2);
      app = mount(App, { target: host2 });

      await waitFor(() => {
        expect(host2.textContent).toContain("Signed in as cf");
      });

      const signOutBtn = Array.from(host2.querySelectorAll("button")).find(
        (btn) => btn.textContent?.trim() === "Sign out",
      );
      signOutBtn!.click();

      await waitFor(() => {
        expect(assignSpy).toHaveBeenCalledWith("/cdn-cgi/access/logout");
      });
    } finally {
      Object.defineProperty(window, "location", {
        configurable: true,
        value: originalLocation,
      });
    }
  });

  it("shows Google SSO link, hides password form, and preserves origin on forward_auth sign-out", async () => {
    forwardAuthEnabled = true;
    registrationOpen = false;

    const host = document.createElement("div");
    document.body.appendChild(host);
    app = mount(App, { target: host });

    await waitFor(() => {
      const link = host.querySelector('a[href="/api/auth/reauth"]') as HTMLAnchorElement | null;
      expect(link?.textContent?.trim()).toBe("Sign in with Google");
      expect(host.querySelector("form")).toBeNull();
    });

    unmountApp();
    host.remove();

    currentUser = {
      id: "00000000-0000-0000-0000-000000000004",
      email: "lan@example.com",
      name: "lan",
      timezone: "UTC",
      createdAt: "2026-04-20T00:00:00Z",
      updatedAt: "2026-04-20T00:00:00.000000Z",
    };
    logoutUrl = "/oauth2/sign_out";
    const assignSpy = vi.fn();
    const originalLocation = window.location;
    Object.defineProperty(window, "location", {
      configurable: true,
      value: { ...originalLocation, origin: "https://app.example.com", assign: assignSpy },
    });

    try {
      const host2 = document.createElement("div");
      document.body.appendChild(host2);
      app = mount(App, { target: host2 });

      await waitFor(() => {
        expect(host2.textContent).toContain("Signed in as lan");
      });

      const signOutBtn = Array.from(host2.querySelectorAll("button")).find(
        (btn) => btn.textContent?.trim() === "Sign out",
      );
      signOutBtn!.click();

      const expectedSignIn =
        "https://app.example.com/oauth2/sign_in?rd=" +
        encodeURIComponent("https://app.example.com/");
      const expectedLogout = `/oauth2/sign_out?rd=${encodeURIComponent(expectedSignIn)}`;
      await waitFor(() => {
        expect(assignSpy).toHaveBeenCalledWith(expectedLogout);
      });
    } finally {
      Object.defineProperty(window, "location", {
        configurable: true,
        value: originalLocation,
      });
    }
  });

  it("shows neutral Sign in again link and hides password form on cold-boot edge redirect", async () => {
    simulateEdgeRedirect = true;

    const host = document.createElement("div");
    document.body.appendChild(host);
    app = mount(App, { target: host });

    await waitFor(() => {
      const link = host.querySelector('a[href="/api/auth/reauth"]') as HTMLAnchorElement | null;
      expect(link?.textContent?.trim()).toBe("Sign in again");
      expect(host.textContent).not.toContain("Cloudflare Access");
      expect(host.querySelector("form")).toBeNull();
    });
  });

  it("renders the household avatar image when avatarUrl is set and initials fallback otherwise", async () => {
    currentUser = {
      id: "00000000-0000-0000-0000-000000000010",
      email: "alice@example.com",
      name: "Alice Smith",
      timezone: "UTC",
      avatarUrl: "/api/users/00000000-0000-0000-0000-000000000010/avatar?v=42",
      createdAt: "2026-04-20T00:00:00Z",
      updatedAt: "2026-04-20T00:00:00.000000Z",
    };

    const host = document.createElement("div");
    document.body.appendChild(host);
    app = mount(App, { target: host });

    await waitFor(() => {
      const img = host.querySelector(".user-avatar") as HTMLImageElement | null;
      expect(img).not.toBeNull();
      expect(img?.getAttribute("src")).toBe(
        "/api/users/00000000-0000-0000-0000-000000000010/avatar?v=42",
      );
      expect(host.querySelector(".user-avatar-fallback")).toBeNull();
    });

    // If the avatar fails to load, fall back to initials instead of showing a broken image
    const img = host.querySelector(".user-avatar") as HTMLImageElement;
    img.dispatchEvent(new Event("error"));
    await waitFor(() => {
      expect(host.querySelector(".user-avatar")).toBeNull();
      expect(host.querySelector(".user-avatar-fallback")?.textContent?.trim()).toBe("AS");
    });

    unmountApp();
    host.remove();

    currentUser = {
      id: "00000000-0000-0000-0000-000000000011",
      email: "alex@example.com",
      name: "Alex Rivera",
      timezone: "UTC",
      avatarUrl: null,
      createdAt: "2026-04-20T00:00:00Z",
      updatedAt: "2026-04-20T00:00:00.000000Z",
    };

    const host2 = document.createElement("div");
    document.body.appendChild(host2);
    app = mount(App, { target: host2 });

    await waitFor(() => {
      expect(host2.querySelector(".user-avatar")).toBeNull();
      expect(host2.querySelector(".user-avatar-fallback")?.textContent?.trim()).toBe("AR");
    });
  });

  it("blocks WebKit pinch-zoom gesture events on coarse-pointer devices and cleans up on unmount", async () => {
    let coarse = true;
    const originalMatchMedia = window.matchMedia;
    Object.defineProperty(window, "matchMedia", {
      configurable: true,
      value: vi.fn((query: string) => ({
        matches: query === "(pointer: coarse)" ? coarse : false,
        media: query,
        onchange: null,
        addListener: () => {},
        removeListener: () => {},
        addEventListener: () => {},
        removeEventListener: () => {},
        dispatchEvent: () => false,
      })),
    });

    try {
      const host = document.createElement("div");
      document.body.appendChild(host);
      app = mount(App, { target: host });

      await waitFor(() => {
        expect(host.querySelector("h1")?.textContent).toBe("Sign in");
      });

      const startCoarse = new Event("gesturestart", { cancelable: true });
      const changeCoarse = new Event("gesturechange", { cancelable: true });
      document.dispatchEvent(startCoarse);
      document.dispatchEvent(changeCoarse);
      expect(startCoarse.defaultPrevented).toBe(true);
      expect(changeCoarse.defaultPrevented).toBe(true);

      coarse = false;
      const startFine = new Event("gesturestart", { cancelable: true });
      document.dispatchEvent(startFine);
      expect(startFine.defaultPrevented).toBe(false);

      coarse = true;
      unmountApp();
      host.remove();

      const startAfterUnmount = new Event("gesturestart", { cancelable: true });
      document.dispatchEvent(startAfterUnmount);
      expect(startAfterUnmount.defaultPrevented).toBe(false);
    } finally {
      Object.defineProperty(window, "matchMedia", {
        configurable: true,
        value: originalMatchMedia,
      });
    }
  });

  it("syncs theme-color content in theme.js across dark, light, and system preference changes", () => {
    const originalAppTheme = window.appTheme;
    const originalMatchMedia = window.matchMedia;
    let systemDark = false;
    const listeners: Array<() => void> = [];
    Object.defineProperty(window, "matchMedia", {
      configurable: true,
      value: vi.fn((query: string) => ({
        get matches() {
          return query === "(prefers-color-scheme: dark)" ? systemDark : false;
        },
        media: query,
        onchange: null,
        addListener: (cb: () => void) => listeners.push(cb),
        removeListener: () => {},
        addEventListener: (_event: string, cb: () => void) => listeners.push(cb),
        removeEventListener: () => {},
        dispatchEvent: () => false,
      })),
    });

    const themeMeta = document.createElement("meta");
    themeMeta.name = "theme-color";
    themeMeta.content = "#ffffff";
    themeMeta.dataset.themeLight = "#ffffff";
    themeMeta.dataset.themeDark = "#161d17";
    document.head.append(themeMeta);

    try {
      localStorage.setItem("theme", "dark");
      new Function(themeScript)();

      expect(document.documentElement.dataset.theme).toBe("dark");
      expect(themeMeta.getAttribute("content")).toBe("#161d17");

      window.appTheme?.set("light");
      expect(themeMeta.getAttribute("content")).toBe("#ffffff");

      window.appTheme?.set("system");
      expect(document.documentElement.hasAttribute("data-theme")).toBe(false);
      expect(themeMeta.getAttribute("content")).toBe("#ffffff");

      systemDark = true;
      for (const listener of listeners) listener();
      expect(themeMeta.getAttribute("content")).toBe("#161d17");

      window.appTheme?.set("light");
      expect(themeMeta.getAttribute("content")).toBe("#ffffff");
      systemDark = true;
      for (const listener of listeners) listener();
      expect(themeMeta.getAttribute("content")).toBe("#ffffff");
    } finally {
      localStorage.removeItem("theme");
      themeMeta.remove();
      window.appTheme = originalAppTheme;
      Object.defineProperty(window, "matchMedia", {
        configurable: true,
        value: originalMatchMedia,
      });
    }
  });

  it("updates timezone from the Settings account card, supports optimistic Undo, and reverts on server error", async () => {
    currentUser = {
      id: "00000000-0000-0000-0000-000000000020",
      email: "tz@example.com",
      name: "TZ User",
      timezone: "UTC",
      createdAt: "2026-04-20T00:00:00Z",
      updatedAt: "2026-04-20T00:00:00.000000Z",
    };

    const host = document.createElement("div");
    document.body.appendChild(host);
    app = mount(App, { target: host });

    await waitFor(() => {
      expect(host.querySelector('button[aria-label="Account settings for TZ User"]')).not.toBeNull();
    });

    (
      host.querySelector('button[aria-label="Account settings for TZ User"]') as HTMLButtonElement
    ).click();

    let select!: HTMLSelectElement;
    await waitFor(() => {
      select = host.querySelector("#account-timezone") as HTMLSelectElement;
      expect(select).not.toBeNull();
      expect(select.value).toBe("UTC");
    });

    // 1. Change timezone -> PATCH /api/auth/me + localStorage snapshot + Undo toast
    select.value = "America/Los_Angeles";
    select.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();

    await waitFor(() => {
      expect(select.value).toBe("America/Los_Angeles");
      expect(host.textContent).toContain("Timezone set to America/Los_Angeles");
    });
    expect(patchMePayloads[0]).toEqual({
      timezone: "America/Los_Angeles",
      expectedUpdatedAt: "2026-04-20T00:00:00.000000Z",
    });

    const savedSnapshot = JSON.parse(
      localStorage.getItem("home-app:auth:v1") ?? "{}",
    ) as { user?: User };
    expect(savedSnapshot.user?.timezone).toBe("America/Los_Angeles");

    // 2. Clicking Undo sends verbatim updatedAt as expectedUpdatedAt and restores UTC.
    const undoBtn = Array.from(host.querySelectorAll("button")).find(
      (btn) => btn.textContent?.trim() === "Undo",
    );
    expect(undoBtn).toBeDefined();
    undoBtn!.click();

    await waitFor(() => {
      expect(select.value).toBe("UTC");
    });
    expect(patchMePayloads[1]).toEqual({
      timezone: "UTC",
      expectedUpdatedAt: "2026-04-20T00:00:00.000001Z",
    });

    // 3. Failed PATCH reverts <select> and renders an inline error alert.
    patchMeHandler = () => jsonResponse({ error: "unknown IANA timezone" }, 400);
    select.value = "Europe/Paris";
    select.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();

    await waitFor(() => {
      expect(host.textContent).toContain("unknown IANA timezone");
      expect(select.value).toBe("UTC");
    });

    // 4. Stale Undo 409 Conflict (even on ABA return to Europe/Paris) shows undo error.
    patchMeHandler = null;
    select.value = "Europe/Paris";
    select.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();

    await waitFor(() => {
      expect(select.value).toBe("Europe/Paris");
      expect(host.textContent).toContain("Timezone set to Europe/Paris");
    });

    // Simulate another tab/MCP changing Europe/Paris -> Asia/Tokyo -> Europe/Paris (new updatedAt).
    currentUser = {
      ...currentUser!,
      timezone: "Europe/Paris",
      updatedAt: "2026-04-20T00:00:01.000000Z",
    };
    const staleUndoBtn = Array.from(host.querySelectorAll("button")).find(
      (btn) => btn.textContent?.trim() === "Undo",
    );
    expect(staleUndoBtn).toBeDefined();
    staleUndoBtn!.click();

    await waitFor(() => {
      expect(host.textContent).toContain("Could not undo:");
    });
    expect(currentUser.timezone).toBe("Europe/Paris");

    // 5. Stale initial save (server already moved to Asia/Tokyo with newer updatedAt) returns 409
    // and revalidates the dropdown to Asia/Tokyo instead of allowing an Undo back to stale Europe/Paris.
    currentUser = {
      ...currentUser!,
      timezone: "Asia/Tokyo",
      updatedAt: "2026-04-20T00:00:02.000000Z",
    };
    select.value = "America/Chicago";
    select.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();

    await waitFor(() => {
      expect(select.value).toBe("Asia/Tokyo");
      expect(host.textContent).toContain("profile was updated elsewhere");
    });
  });

  it("ignores late PATCH response after sign-out and prevents stale bootstrap from clobbering a newer PATCH", async () => {
    currentUser = {
      id: "00000000-0000-0000-0000-000000000021",
      email: "race@example.com",
      name: "Race User",
      timezone: "UTC",
      createdAt: "2026-04-20T00:00:00Z",
      updatedAt: "2026-04-20T00:00:00.000000Z",
    };

    const host = document.createElement("div");
    document.body.appendChild(host);
    app = mount(App, { target: host });

    await waitFor(() => {
      expect(
        host.querySelector('button[aria-label="Account settings for Race User"]'),
      ).not.toBeNull();
    });
    (
      host.querySelector('button[aria-label="Account settings for Race User"]') as HTMLButtonElement
    ).click();

    let select!: HTMLSelectElement;
    await waitFor(() => {
      select = host.querySelector("#account-timezone") as HTMLSelectElement;
      expect(select).not.toBeNull();
    });

    // 1. Trigger a bootstrap GET /api/auth/me (via online event) that captures the old UTC profile,
    // complete PATCH to Europe/Berlin while that GET is still pending, then release the stale GET.
    const staleBootstrapUser = { ...currentUser };
    holdNextGetMe = true;
    window.dispatchEvent(new Event("online"));
    await waitFor(() => {
      expect(pendingGetMe).not.toBeNull();
    });

    select.value = "Europe/Berlin";
    select.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    await waitFor(() => {
      expect(select.value).toBe("Europe/Berlin");
    });

    pendingGetMe!(jsonResponse(staleBootstrapUser));
    pendingGetMe = null;
    await new Promise((r) => setTimeout(r, 25));
    flushSync();
    expect(select.value).toBe("Europe/Berlin");
    const snapAfterBootstrap = JSON.parse(
      localStorage.getItem("home-app:auth:v1") ?? "{}",
    ) as { user?: User };
    expect(snapAfterBootstrap.user?.timezone).toBe("Europe/Berlin");

    // 2. Start PATCH while signed in, confirm control disables while in flight, then sign out
    // before PATCH resolves; resolving the old PATCH must NOT restore a signed-out session.
    let resolvePatch!: (resp: Response) => void;
    patchMeHandler = () =>
      new Promise<Response>((resolve) => {
        resolvePatch = resolve;
      });

    select.value = "Asia/Tokyo";
    select.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    expect(select.disabled).toBe(true);

    const signOutBtn = Array.from(host.querySelectorAll("button")).find(
      (btn) => btn.textContent?.trim() === "Sign out",
    )!;
    signOutBtn.click();

    await waitFor(() => {
      expect(host.querySelector("h1")?.textContent).toBe("Sign in");
    });

    resolvePatch(
      jsonResponse({
        id: "00000000-0000-0000-0000-000000000021",
        email: "race@example.com",
        name: "Race User",
        timezone: "Asia/Tokyo",
        createdAt: "2026-04-20T00:00:00Z",
        updatedAt: "2026-04-20T00:00:02.000000Z",
      }),
    );
    await new Promise((r) => setTimeout(r, 30));
    flushSync();
    expect(host.querySelector("h1")?.textContent).toBe("Sign in");
    expect(localStorage.getItem("home-app:auth:v1")).toBeNull();
  });

  it("supports Use browser timezone button and falls back cleanly when Intl.supportedValuesOf is unavailable", async () => {
    const intlObj = Intl as unknown as {
      supportedValuesOf?: (key: string) => string[];
    };
    const originalSupportedValuesOf = intlObj.supportedValuesOf;
    const originalDateTimeFormat = Intl.DateTimeFormat;
    intlObj.supportedValuesOf = () => {
      throw new Error("unsupported");
    };
    vi.spyOn(Intl, "DateTimeFormat").mockImplementation(
      () =>
        ({
          resolvedOptions: () => ({ timeZone: "America/Denver" }),
        }) as Intl.DateTimeFormat,
    );

    try {
      currentUser = {
        id: "00000000-0000-0000-0000-000000000022",
        email: "browser@example.com",
        name: "Browser User",
        timezone: "UTC",
        createdAt: "2026-04-20T00:00:00Z",
        updatedAt: "2026-04-20T00:00:00.000000Z",
      };

      const host = document.createElement("div");
      document.body.appendChild(host);
      app = mount(App, { target: host });

      await waitFor(() => {
        expect(
          host.querySelector('button[aria-label="Account settings for Browser User"]'),
        ).not.toBeNull();
      });
      (
        host.querySelector(
          'button[aria-label="Account settings for Browser User"]',
        ) as HTMLButtonElement
      ).click();

      let useBrowserBtn: HTMLButtonElement | undefined;
      await waitFor(() => {
        const select = host.querySelector("#account-timezone") as HTMLSelectElement | null;
        expect(select).not.toBeNull();
        const optionValues = Array.from(select!.options).map((o) => o.value);
        expect(optionValues).toEqual(["America/Denver", "UTC"]);
        useBrowserBtn = Array.from(host.querySelectorAll("button")).find(
          (btn) => btn.textContent?.trim() === "Use America/Denver",
        );
        expect(useBrowserBtn).toBeDefined();
      });

      useBrowserBtn!.click();
      await waitFor(() => {
        const select = host.querySelector("#account-timezone") as HTMLSelectElement;
        expect(select.value).toBe("America/Denver");
        const remainingBtn = Array.from(host.querySelectorAll("button")).find(
          (btn) => btn.textContent?.trim() === "Use America/Denver",
        );
        expect(remainingBtn).toBeUndefined();
      });
    } finally {
      intlObj.supportedValuesOf = originalSupportedValuesOf;
      Intl.DateTimeFormat = originalDateTimeFormat;
    }
  });

  it("syncs cross-tab profile broadcasts by microsecond updatedAt without breaking bootstrap verification or Undo isolation", async () => {
    const userId = "00000000-0000-0000-0000-000000000023";
    const baseUser: User = {
      id: userId,
      email: "sync@example.com",
      name: "Sync User",
      timezone: "UTC",
      createdAt: "2026-04-20T00:00:00Z",
      updatedAt: "2026-04-20T00:00:00.000010Z",
    };
    currentUser = baseUser;
    localStorage.setItem(
      "home-app:auth:v1",
      JSON.stringify({
        user: baseUser,
        registrationOpen: false,
        cloudflareAccessEnabled: false,
        forwardAuthEnabled: false,
      }),
    );

    // Hold initial bootstrap GET /api/auth/me while a newer profile arrives over BroadcastChannel.
    holdNextGetMe = true;
    const host = document.createElement("div");
    document.body.appendChild(host);
    app = mount(App, { target: host });

    await waitFor(() => {
      expect(pendingGetMe).not.toBeNull();
      expect(
        host.querySelector('button[aria-label="Account settings for Sync User"]'),
      ).not.toBeNull();
    });
    (
      host.querySelector('button[aria-label="Account settings for Sync User"]') as HTMLButtonElement
    ).click();

    let select!: HTMLSelectElement;
    await waitFor(() => {
      select = host.querySelector("#account-timezone") as HTMLSelectElement;
      expect(select).not.toBeNull();
      expect(select.value).toBe("UTC");
    });

    const peerChannel = new BroadcastChannel("home-app:auth");
    try {
      // 1. Different-user broadcast is ignored.
      peerChannel.postMessage({
        type: "user",
        user: { ...baseUser, id: "00000000-0000-0000-0000-000000000099", timezone: "Asia/Tokyo" },
      });
      await new Promise((r) => setTimeout(r, 20));
      flushSync();
      expect(select.value).toBe("UTC");

      // 2. Older microsecond broadcast (same millisecond) is ignored.
      peerChannel.postMessage({
        type: "user",
        user: { ...baseUser, timezone: "Asia/Tokyo", updatedAt: "2026-04-20T00:00:00.000009Z" },
      });
      await new Promise((r) => setTimeout(r, 20));
      flushSync();
      expect(select.value).toBe("UTC");

      // 3. Newer microsecond broadcast applies during pending bootstrap; releasing stale GET
      // must keep the newer timezone instead of reverting to UTC.
      const newerBroadcastUser: User = {
        ...baseUser,
        timezone: "Europe/Paris",
        updatedAt: "2026-04-20T00:00:00.000011Z",
      };
      peerChannel.postMessage({ type: "user", user: newerBroadcastUser });
      await waitFor(() => {
        expect(select.value).toBe("Europe/Paris");
      });

      pendingGetMe!(jsonResponse(baseUser));
      pendingGetMe = null;
      await new Promise((r) => setTimeout(r, 20));
      flushSync();
      expect(select.value).toBe("Europe/Paris");

      // 4. Start a PATCH to America/Chicago (receipt T1), then receive a newer tab B broadcast (T2, Asia/Tokyo)
      // before our PATCH resolves. Local state must stay Asia/Tokyo, and clicking Undo must send T1 (getting 409).
      let resolvePatch!: (resp: Response) => void;
      patchMeHandler = () =>
        new Promise<Response>((resolve) => {
          resolvePatch = resolve;
        });

      select.value = "America/Chicago";
      select.dispatchEvent(new Event("change", { bubbles: true }));
      flushSync();

      const tabBUser: User = {
        ...baseUser,
        timezone: "Asia/Tokyo",
        updatedAt: "2026-04-20T00:00:00.000030Z",
      };
      currentUser = tabBUser;
      peerChannel.postMessage({ type: "user", user: tabBUser });
      await waitFor(() => {
        expect(select.value).toBe("Asia/Tokyo");
      });

      patchMeHandler = null;
      resolvePatch(
        jsonResponse({
          ...baseUser,
          timezone: "America/Chicago",
          updatedAt: "2026-04-20T00:00:00.000020Z",
        }),
      );

      let undoBtn: HTMLButtonElement | undefined;
      await waitFor(() => {
        undoBtn = Array.from(host.querySelectorAll("button")).find(
          (btn) => btn.textContent?.trim() === "Undo",
        );
        expect(undoBtn).toBeDefined();
      });
      // Displayed state stayed on tab B's newer Asia/Tokyo.
      expect(select.value).toBe("Asia/Tokyo");

      // Undo sends this tab's older receipt (000020Z) and gets 409 without clobbering tab B.
      undoBtn!.click();
      await waitFor(() => {
        expect(host.textContent).toContain("Could not undo:");
      });
      expect(patchMePayloads[patchMePayloads.length - 1]).toEqual({
        timezone: "Europe/Paris",
        expectedUpdatedAt: "2026-04-20T00:00:00.000020Z",
      });
      expect(currentUser.timezone).toBe("Asia/Tokyo");
    } finally {
      peerChannel.close();
    }
  });

  it("releases profile mutation lock on sign-out/sign-in and ignores stale bootstrap 401/redirect after confirmed PATCH", async () => {
    currentUser = {
      id: "00000000-0000-0000-0000-000000000001",
      email: "alice@example.com",
      name: "Alice",
      timezone: "UTC",
      createdAt: "2026-04-20T00:00:00Z",
      updatedAt: "2026-04-20T00:00:00.000000Z",
    };

    const host = document.createElement("div");
    document.body.appendChild(host);
    app = mount(App, { target: host });

    await waitFor(() => {
      expect(host.querySelector('button[aria-label="Account settings for Alice"]')).not.toBeNull();
    });
    (
      host.querySelector('button[aria-label="Account settings for Alice"]') as HTMLButtonElement
    ).click();

    let select!: HTMLSelectElement;
    await waitFor(() => {
      select = host.querySelector("#account-timezone") as HTMLSelectElement;
      expect(select).not.toBeNull();
    });

    // 1. Hold a bootstrap GET /api/auth/me, confirm a PATCH to Europe/Berlin, then release
    // the stale GET as 401; the confirmed session must stay signed in on Europe/Berlin.
    holdNextGetMe = true;
    window.dispatchEvent(new Event("online"));
    await waitFor(() => {
      expect(pendingGetMe).not.toBeNull();
    });

    select.value = "Europe/Berlin";
    select.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    await waitFor(() => {
      expect(select.value).toBe("Europe/Berlin");
    });

    pendingGetMe!(jsonResponse({ error: "authentication required" }, 401));
    pendingGetMe = null;
    await new Promise((r) => setTimeout(r, 25));
    flushSync();
    expect(host.querySelector("h1")?.textContent).toBe("Settings");
    expect(select.value).toBe("Europe/Berlin");

    // Same protection for a stale Cloudflare Access opaqueredirect bootstrap response.
    holdNextGetMe = true;
    window.dispatchEvent(new Event("online"));
    await waitFor(() => {
      expect(pendingGetMe).not.toBeNull();
    });

    select.value = "Asia/Tokyo";
    select.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    await waitFor(() => {
      expect(select.value).toBe("Asia/Tokyo");
    });

    pendingGetMe!({
      type: "opaqueredirect",
      status: 0,
      ok: false,
      headers: new Headers(),
      text: async () => "",
    } as unknown as Response);
    pendingGetMe = null;
    await new Promise((r) => setTimeout(r, 25));
    flushSync();
    expect(host.querySelector('a[href="/api/auth/reauth"]')).toBeNull();
    expect(select.value).toBe("Asia/Tokyo");

    // 2. Start a pending PATCH, sign out and sign back in; the new session must NOT be locked,
    // and settling the old PATCH must not break the new session's in-flight save.
    let resolveOldPatch!: (resp: Response) => void;
    patchMeHandler = () =>
      new Promise<Response>((resolve) => {
        resolveOldPatch = resolve;
      });

    select.value = "America/Denver";
    select.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    expect(select.disabled).toBe(true);

    const signOutBtn = Array.from(host.querySelectorAll("button")).find(
      (btn) => btn.textContent?.trim() === "Sign out",
    )!;
    signOutBtn.click();
    await waitFor(() => {
      expect(host.querySelector("h1")?.textContent).toBe("Sign in");
    });

    // Sign back in while old PATCH is still unresolved.
    patchMeHandler = null;
    setInputValue(host.querySelector("#auth-email") as HTMLInputElement, "alice@example.com");
    setInputValue(
      host.querySelector("#auth-password") as HTMLInputElement,
      "correct-horse-battery",
    );
    host
      .querySelector("form")!
      .dispatchEvent(new SubmitEvent("submit", { bubbles: true, cancelable: true }));

    await waitFor(() => {
      expect(host.querySelector('button[aria-label="Account settings for Alice"]')).not.toBeNull();
    });
    (
      host.querySelector('button[aria-label="Account settings for Alice"]') as HTMLButtonElement
    ).click();

    await waitFor(() => {
      select = host.querySelector("#account-timezone") as HTMLSelectElement;
      expect(select).not.toBeNull();
      expect(select.disabled).toBe(false);
    });

    // New session can immediately save a timezone, and settling the old PATCH is ignored.
    let resolveNewPatch!: (resp: Response) => void;
    patchMeHandler = () =>
      new Promise<Response>((resolve) => {
        resolveNewPatch = resolve;
      });
    select.value = "Europe/London";
    select.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    expect(select.disabled).toBe(true);

    // Settling the old session's PATCH must not unlock the new session's in-flight PATCH.
    resolveOldPatch(jsonResponse({ error: "authentication required" }, 401));
    await new Promise((r) => setTimeout(r, 25));
    flushSync();
    expect(select.disabled).toBe(true);
    expect(host.querySelector("h1")?.textContent).toBe("Settings");

    resolveNewPatch(
      jsonResponse({
        ...currentUser!,
        timezone: "Europe/London",
        updatedAt: "2026-04-20T00:00:05.000000Z",
      }),
    );
    await waitFor(() => {
      expect(select.disabled).toBe(false);
      expect(select.value).toBe("Europe/London");
    });
  });

  it("omits expectedUpdatedAt and Undo when saving from an unversioned legacy snapshot, then enables Undo once versioned", async () => {
    const userId = "00000000-0000-0000-0000-000000000024";
    currentUser = {
      id: userId,
      email: "legacy@example.com",
      name: "Legacy User",
      timezone: "UTC",
      createdAt: "2026-04-20T00:00:00Z",
      updatedAt: "2026-04-20T00:00:00.000000Z",
    };
    localStorage.setItem(
      "home-app:auth:v1",
      JSON.stringify({
        user: {
          id: userId,
          email: "legacy@example.com",
          name: "Legacy User",
          createdAt: "2026-04-20T00:00:00Z",
        },
        registrationOpen: false,
        cloudflareAccessEnabled: false,
        forwardAuthEnabled: false,
      }),
    );

    holdNextGetMe = true;
    const host = document.createElement("div");
    document.body.appendChild(host);
    app = mount(App, { target: host });

    await waitFor(() => {
      expect(pendingGetMe).not.toBeNull();
      expect(
        host.querySelector('button[aria-label="Account settings for Legacy User"]'),
      ).not.toBeNull();
    });
    (
      host.querySelector(
        'button[aria-label="Account settings for Legacy User"]',
      ) as HTMLButtonElement
    ).click();

    let select!: HTMLSelectElement;
    await waitFor(() => {
      select = host.querySelector("#account-timezone") as HTMLSelectElement;
      expect(select).not.toBeNull();
      expect(select.value).toBe("UTC");
    });

    // First save from unversioned snapshot omits expectedUpdatedAt and shows toast without Undo.
    select.value = "America/Chicago";
    select.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();

    await waitFor(() => {
      expect(select.value).toBe("America/Chicago");
      expect(host.textContent).toContain("Timezone set to America/Chicago");
    });
    expect(patchMePayloads[0]).toEqual({ timezone: "America/Chicago" });
    expect(
      Array.from(host.querySelectorAll("button")).find((btn) => btn.textContent?.trim() === "Undo"),
    ).toBeUndefined();

    // Subsequent save now has server-issued updatedAt, sends expectedUpdatedAt, and offers Undo.
    select.value = "Europe/Paris";
    select.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();

    await waitFor(() => {
      expect(select.value).toBe("Europe/Paris");
      expect(host.textContent).toContain("Timezone set to Europe/Paris");
      expect(
        Array.from(host.querySelectorAll("button")).find(
          (btn) => btn.textContent?.trim() === "Undo",
        ),
      ).toBeDefined();
    });
    expect(patchMePayloads[1]).toEqual({
      timezone: "Europe/Paris",
      expectedUpdatedAt: "2026-04-20T00:00:00.000001Z",
    });
  });

  it("hydrates, persists, and updates uploadsEnabled from /api/app", async () => {
    const userId = "00000000-0000-4000-8000-000000000099";
    currentUser = {
      id: userId,
      email: "uploads@example.com",
      name: "Upload User",
      timezone: "UTC",
      createdAt: "2026-04-20T00:00:00Z",
      updatedAt: "2026-04-20T00:00:00Z",
    };

    // Legacy snapshot without uploadsEnabled defaults to false before bootstrap completes.
    localStorage.setItem(
      "home-app:auth:v1",
      JSON.stringify({
        user: currentUser,
        registrationOpen: false,
        cloudflareAccessEnabled: false,
        forwardAuthEnabled: false,
      }),
    );

    let authRef: AuthStore | null = null;
    uploadsEnabled = true;
    failAppBootstrap = true;
    const host = document.createElement("div");
    document.body.appendChild(host);
    app = mount(ProviderHarness, {
      target: host,
      props: {
        provider: "auth",
        onAuth: (store: AuthStore) => {
          authRef = store;
        },
      },
    });

    await waitFor(() => {
      expect(host.querySelector('[data-uploads="false"]')).not.toBeNull();
    });

    // Revalidating with uploadsEnabled=true updates the signal and persists to snapshot.
    failAppBootstrap = false;
    await authRef!.revalidate();
    await waitFor(() => {
      expect(host.querySelector('[data-uploads="true"]')).not.toBeNull();
    });
    const saved = JSON.parse(localStorage.getItem("home-app:auth:v1") ?? "{}") as {
      uploadsEnabled?: boolean;
    };
    expect(saved.uploadsEnabled).toBe(true);
    unmountApp();
    host.remove();

    // Cold offline launch hydrates uploadsEnabled=true from the persisted snapshot, then flips
    // back to false when server revalidation reports uploads disabled.
    failAppBootstrap = true;
    const host2 = document.createElement("div");
    document.body.appendChild(host2);
    app = mount(ProviderHarness, {
      target: host2,
      props: {
        provider: "auth",
        onAuth: (store: AuthStore) => {
          authRef = store;
        },
      },
    });
    await waitFor(() => {
      expect(host2.querySelector('[data-uploads="true"]')).not.toBeNull();
    });

    failAppBootstrap = false;
    uploadsEnabled = false;
    await authRef!.revalidate();
    await waitFor(() => {
      expect(host2.querySelector('[data-uploads="false"]')).not.toBeNull();
    });
  });

  it("atomically revokes push during logout, guards user mismatch, unsubscribes locally before SSO redirect, and cleans up on 401", async () => {
    const events: string[] = [];
    let failLogout: false | "500" | "mismatch" = false;
    let rejectLocalUnsub = false;
    let failSubsList = false;
    let failNextGetSub = false;
    let holdNextGetSub: (() => void) | null = null;
    const localSub = {
      endpoint: "https://push.example.com/sub/auth-test",
      options: { applicationServerKey: null },
      toJSON: () => ({
        endpoint: "https://push.example.com/sub/auth-test",
        keys: { p256dh: "BAuthTestKey", auth: "AuthTestSecret" },
      }),
      unsubscribe: vi.fn(async () => {
        events.push("local.unsubscribe");
        if (rejectLocalUnsub) {
          throw new Error("push service unavailable");
        }
        return true;
      }),
    };

    const originalSw = Object.getOwnPropertyDescriptor(navigator, "serviceWorker");
    const originalPushManager = Object.getOwnPropertyDescriptor(window, "PushManager");
    const originalLocation = window.location;
    const assignSpy = vi.fn((url: string | URL) => {
      events.push(`redirect:${String(url)}`);
    });
    Object.defineProperty(window, "location", {
      configurable: true,
      value: { ...originalLocation, assign: assignSpy },
    });

    const baseFetch = globalThis.fetch;
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const req = input instanceof Request ? input : new Request(input, init);
        const url = new URL(req.url, window.location.origin);
        if (url.pathname === "/api/push/unsubscribe" && req.method === "POST") {
          events.push("POST /api/push/unsubscribe");
          return new Response(null, { status: 204 });
        }
        if (url.pathname === "/api/push/subscriptions" && req.method === "GET") {
          if (failSubsList) {
            return jsonResponse({ error: "temporary failure" }, 503);
          }
          return jsonResponse(
            currentUser?.id === "user-push-1"
              ? [
                  {
                    endpoint: localSub.endpoint,
                    createdAt: "2026-01-01T00:00:00Z",
                  },
                ]
              : [],
          );
        }
        if (url.pathname === "/api/push/subscribe" && req.method === "POST") {
          events.push(
            `POST /api/push/subscribe:${req.headers.get("X-Expected-User-Id") ?? ""}`,
          );
          return new Response(null, { status: 204 });
        }
        if (url.pathname === "/api/auth/logout" && req.method === "POST") {
          const text = await req.text();
          const parsed = text ? (JSON.parse(text) as { pushEndpoint?: string }) : {};
          events.push(
            `POST /api/auth/logout:${req.headers.get("X-Expected-User-Id") ?? ""}:${parsed.pushEndpoint ?? ""}`,
          );
          if (failLogout === "500") {
            return jsonResponse({ error: "logout failed" }, 500);
          }
          if (failLogout === "mismatch") {
            return new Response(JSON.stringify({ error: "active session mismatch" }), {
              status: 409,
              headers: {
                "content-type": "application/json",
                "x-user-mismatch": "1",
              },
            });
          }
          return jsonResponse({ logoutUrl });
        }
        return baseFetch(input, init);
      }),
    );

    try {
      Object.defineProperty(window, "PushManager", {
        configurable: true,
        value: function PushManager() {},
      });
      Object.defineProperty(navigator, "serviceWorker", {
        configurable: true,
        value: {
          getRegistration: vi.fn(async () => ({
            pushManager: {
              getSubscription: vi.fn(async () => {
                if (holdNextGetSub && authRef?.loggingOut()) {
                  const release = holdNextGetSub;
                  holdNextGetSub = null;
                  await new Promise<void>((resolve) => {
                    release();
                    setTimeout(resolve, 25);
                  });
                }
                if (failNextGetSub) {
                  failNextGetSub = false;
                  throw new Error("transient SW lookup failure");
                }
                return localSub;
              }),
            },
          })),
        },
      });

      currentUser = {
        id: "user-push-1",
        email: "push@example.com",
        name: "Push User",
        timezone: "UTC",
        createdAt: "2026-01-01T00:00:00Z",
        updatedAt: "2026-01-01T00:00:00Z",
      };

      let authRef: AuthStore | null = null;
      const host = document.createElement("div");
      document.body.appendChild(host);
      app = mount(ProviderHarness, {
        target: host,
        props: {
          provider: "auth",
          onAuth: (store: AuthStore) => {
            authRef = store;
          },
        },
      });
      await waitFor(() => {
        expect(host.querySelector('[data-user="user-push-1"]')).not.toBeNull();
      });

      // 1. Failed logout leaves push untouched on the server (no separate unsubscribe or restore) and skips local unsubscribe.
      failLogout = "500";
      const failedRes = await authRef!.logout();
      expect(failedRes.error).toBe("logout failed");
      expect(events).toEqual([
        `POST /api/auth/logout:user-push-1:${localSub.endpoint}`,
      ]);

      // 1b. 409 x-user-mismatch aborts without clearing local state or calling local.unsubscribe, and reconciles bootstrap.
      events.length = 0;
      failLogout = "mismatch";
      currentUser = {
        id: "user-push-2",
        email: "push2@example.com",
        name: "Push User 2",
        timezone: "UTC",
        createdAt: "2026-01-01T00:00:00Z",
        updatedAt: "2026-01-01T00:00:00Z",
      };
      const mismatchRes = await authRef!.logout();
      expect(mismatchRes.error).toBe("active session mismatch");
      expect(events).not.toContain("local.unsubscribe");
      await waitFor(() => {
        expect(host.querySelector('[data-user="user-push-2"]')).not.toBeNull();
      });

      // Restore user-push-1 for remaining checks.
      currentUser = {
        id: "user-push-1",
        email: "push@example.com",
        name: "Push User",
        timezone: "UTC",
        createdAt: "2026-01-01T00:00:00Z",
        updatedAt: "2026-01-01T00:00:00Z",
      };
      await authRef!.revalidate();
      await waitFor(() => {
        expect(host.querySelector('[data-user="user-push-1"]')).not.toBeNull();
      });

      // 2. Successful SSO logout sends one atomic POST /api/auth/logout with pushEndpoint + X-Expected-User-Id,
      //    runs local unsubscribe (even if it rejects), and STILL completes clearing auth and redirecting.
      events.length = 0;
      failLogout = false;
      rejectLocalUnsub = true;
      logoutUrl = "/oauth2/sign_out";
      const okRes = await authRef!.logout();
      expect(okRes.error).toBeUndefined();
      expect(events[0]).toBe(
        `POST /api/auth/logout:user-push-1:${localSub.endpoint}`,
      );
      expect(events[1]).toBe("local.unsubscribe");
      expect(events[2]).toContain("redirect:/oauth2/sign_out");
      await waitFor(() => {
        expect(host.querySelector('[data-user="none"]')).not.toBeNull();
      });

      // 2b. Mid-logout 401 during capture must NOT falsely abort logout (SSO redirect still runs).
      events.length = 0;
      rejectLocalUnsub = false;
      currentUser = {
        id: "user-push-1",
        email: "push@example.com",
        name: "Push User",
        timezone: "UTC",
        createdAt: "2026-01-01T00:00:00Z",
        updatedAt: "2026-01-01T00:00:00Z",
      };
      await authRef!.revalidate();
      await waitFor(() => {
        expect(host.querySelector('[data-user="user-push-1"]')).not.toBeNull();
      });
      holdNextGetSub = () => {
        authRef!.markUnauthorized();
      };
      logoutUrl = "/oauth2/sign_out";
      const mid401Res = await authRef!.logout();
      expect(mid401Res.error).toBeUndefined();
      expect(events).toContain(
        `POST /api/auth/logout:user-push-1:${localSub.endpoint}`,
      );
      expect(events.some((e) => e.startsWith("redirect:/oauth2/sign_out"))).toBe(true);

      // 3. Re-sign in and trigger 401 -> locally unsubscribes WITHOUT calling POST /api/push/unsubscribe.
      events.length = 0;
      rejectLocalUnsub = false;
      currentUser = {
        id: "user-push-1",
        email: "push@example.com",
        name: "Push User",
        timezone: "UTC",
        createdAt: "2026-01-01T00:00:00Z",
        updatedAt: "2026-01-01T00:00:00Z",
      };
      await authRef!.revalidate();
      await waitFor(() => {
        expect(host.querySelector('[data-user="user-push-1"]')).not.toBeNull();
      });
      authRef!.markUnauthorized();
      await waitFor(() => {
        expect(events).toContain("local.unsubscribe");
      });
      expect(events).not.toContain("POST /api/push/unsubscribe");

      // 4. Shared-device user switch retries foreign-subscription cleanup on next revalidation after a 503.
      events.length = 0;
      currentUser = {
        id: "user-push-1",
        email: "push@example.com",
        name: "Push User",
        timezone: "UTC",
        createdAt: "2026-01-01T00:00:00Z",
        updatedAt: "2026-01-01T00:00:00Z",
      };
      await authRef!.revalidate();
      await waitFor(() => {
        expect(host.querySelector('[data-user="user-push-1"]')).not.toBeNull();
      });
      failSubsList = true;
      currentUser = {
        id: "user-push-2",
        email: "push2@example.com",
        name: "Push User 2",
        timezone: "UTC",
        createdAt: "2026-01-01T00:00:00Z",
        updatedAt: "2026-01-01T00:00:00Z",
      };
      await authRef!.revalidate();
      await new Promise((r) => setTimeout(r, 20));
      expect(events).not.toContain("local.unsubscribe");

      // Next same-user revalidation retries and tears down the foreign subscription.
      failSubsList = false;
      await authRef!.revalidate();
      await waitFor(() => {
        expect(events).toContain("local.unsubscribe");
      });
      expect(events).not.toContain("POST /api/push/unsubscribe");

      // 5. Failed pre-logout capture still sends logout without pushEndpoint and retries local unsubscribe before SSO redirect.
      events.length = 0;
      failNextGetSub = true;
      logoutUrl = "/oauth2/sign_out";
      const retryLogoutRes = await authRef!.logout();
      expect(retryLogoutRes.error).toBeUndefined();
      expect(events[0]).toBe("POST /api/auth/logout:user-push-2:");
      expect(events[1]).toBe("local.unsubscribe");
      expect(events[2]).toContain("redirect:/oauth2/sign_out");

      // 6. Hydrating from cached localStorage snapshot runs ownership cleanup on first same-user server verification.
      unmountApp();
      host.remove();
      events.length = 0;
      currentUser = {
        id: "user-push-2",
        email: "push2@example.com",
        name: "Push User 2",
        timezone: "UTC",
        createdAt: "2026-01-01T00:00:00Z",
        updatedAt: "2026-01-01T00:00:00Z",
      };
      localStorage.setItem(
        "home-app:auth:v1",
        JSON.stringify({
          user: currentUser,
          registrationOpen: false,
          cloudflareAccessEnabled: false,
          forwardAuthEnabled: false,
          uploadsEnabled: false,
        }),
      );
      const hostHydrated = document.createElement("div");
      document.body.appendChild(hostHydrated);
      app = mount(ProviderHarness, {
        target: hostHydrated,
        props: {
          provider: "auth",
          onAuth: (store: AuthStore) => {
            authRef = store;
          },
        },
      });
      await waitFor(() => {
        expect(events).toContain("local.unsubscribe");
      });
    } finally {
      Object.defineProperty(window, "location", {
        configurable: true,
        value: originalLocation,
      });
      if (originalSw) {
        Object.defineProperty(navigator, "serviceWorker", originalSw);
      } else {
        delete (navigator as unknown as Record<string, unknown>).serviceWorker;
      }
      if (originalPushManager) {
        Object.defineProperty(window, "PushManager", originalPushManager);
      } else {
        delete (window as unknown as Record<string, unknown>).PushManager;
      }
    }
  });

  it("hides Notifications in Settings when VAPID is disabled and supports single-button enable, test, and disable when enabled", async () => {
    currentUser = {
      id: "00000000-0000-0000-0000-000000000030",
      email: "push@example.com",
      name: "Push User",
      timezone: "UTC",
      createdAt: "2026-04-20T00:00:00Z",
      updatedAt: "2026-04-20T00:00:00.000000Z",
    };

    const originalSw = Object.getOwnPropertyDescriptor(navigator, "serviceWorker");
    const originalPm = Object.getOwnPropertyDescriptor(window, "PushManager");
    const originalNotif = Object.getOwnPropertyDescriptor(window, "Notification");

    let currentSub: {
      endpoint: string;
      options: { applicationServerKey: ArrayBuffer | null };
      toJSON: () => { endpoint: string; keys: { p256dh: string; auth: string } };
      unsubscribe: ReturnType<typeof vi.fn>;
    } | null = null;
    let perm: NotificationPermission = "default";
    const requestPermission = vi.fn(async () => {
      perm = "granted";
      return perm;
    });
    const subscribe = vi.fn(async () => {
      perm = "granted";
      currentSub = {
        endpoint: "https://web.push.apple.com/settings-one-tap",
        options: { applicationServerKey: null },
        toJSON: () => ({
          endpoint: "https://web.push.apple.com/settings-one-tap",
          keys: { p256dh: "BSettingsKey", auth: "SettingsAuth" },
        }),
        unsubscribe: vi.fn(async () => {
          currentSub = null;
          return true;
        }),
      };
      return currentSub;
    });
    const registration = {
      active: {},
      pushManager: {
        getSubscription: vi.fn(async () => currentSub),
        subscribe,
      },
    };

    try {
      Object.defineProperty(navigator, "serviceWorker", {
        configurable: true,
        value: {
          getRegistration: vi.fn(async () => registration),
          ready: Promise.resolve(registration),
        },
      });
      Object.defineProperty(window, "PushManager", {
        configurable: true,
        value: function PushManager() {},
      });
      Object.defineProperty(window, "Notification", {
        configurable: true,
        value: {
          get permission() {
            return perm;
          },
          requestPermission,
        },
      });

      // 1. Hidden when VAPID is disabled on the server.
      const host = document.createElement("div");
      document.body.appendChild(host);
      app = mount(App, { target: host });

      await waitFor(() => {
        expect(
          host.querySelector('button[aria-label="Account settings for Push User"]'),
        ).not.toBeNull();
      });
      (
        host.querySelector(
          'button[aria-label="Account settings for Push User"]',
        ) as HTMLButtonElement
      ).click();

      await waitFor(() => {
        expect(host.querySelector("#account-timezone")).not.toBeNull();
      });
      expect(host.querySelector("#notifications-heading")).toBeNull();

      unmountApp();
      host.remove();

      // 2. Single-button enable when VAPID is enabled.
      pushVapidEnabled = true;
      pushVapidPublicKey = "BAECAwQ";
      const host2 = document.createElement("div");
      document.body.appendChild(host2);
      app = mount(App, { target: host2 });

      await waitFor(() => {
        expect(
          host2.querySelector('button[aria-label="Account settings for Push User"]'),
        ).not.toBeNull();
      });
      (
        host2.querySelector(
          'button[aria-label="Account settings for Push User"]',
        ) as HTMLButtonElement
      ).click();

      let enableBtn: HTMLButtonElement | undefined;
      await waitFor(() => {
        expect(host2.querySelector("#notifications-heading")?.textContent?.trim()).toBe(
          "Notifications",
        );
        enableBtn = Array.from(host2.querySelectorAll("button")).find(
          (btn) => btn.textContent?.trim() === "Enable notifications",
        );
        expect(enableBtn).toBeDefined();
        expect(enableBtn!.disabled).toBe(false);
      });
      // Click immediately with no artificial delay: pre-warmed active registration is already ready.
      enableBtn!.click();
      // One-tap fast path must invoke pushManager.subscribe() synchronously before any await.
      expect(subscribe).toHaveBeenCalledTimes(1);

      await waitFor(() => {
        expect(host2.textContent).toContain("Notifications are enabled on this device.");
      });
      expect(requestPermission).not.toHaveBeenCalled();
      expect(pushSubscriptions.map((s) => s.endpoint)).toEqual([
        "https://web.push.apple.com/settings-one-tap",
      ]);

      // Transient network error on focus must NOT hide the Notifications card.
      failPushVapid = true;
      window.dispatchEvent(new Event("focus"));
      await new Promise((r) => setTimeout(r, 20));
      flushSync();
      expect(host2.querySelector("#notifications-heading")).not.toBeNull();
      expect(host2.textContent).toContain("Notifications are enabled on this device.");
      failPushVapid = false;

      const testBtn = Array.from(host2.querySelectorAll("button")).find(
        (btn) => btn.textContent?.trim() === "Send test",
      )!;
      testBtn.click();
      await waitFor(() => {
        expect(pushTestCalls).toBe(1);
        expect(host2.textContent).toContain("Test notification sent");
      });

      const disableBtn = Array.from(host2.querySelectorAll("button")).find(
        (btn) => btn.textContent?.trim() === "Disable",
      )!;
      disableBtn.click();
      await waitFor(() => {
        expect(
          Array.from(host2.querySelectorAll("button")).find(
            (btn) => btn.textContent?.trim() === "Enable notifications",
          ),
        ).toBeDefined();
      });
      expect(pushSubscriptions).toEqual([]);
      unmountApp();
      host2.remove();

      // 3. Delayed SW activation holds Enable disabled as "Preparing..." until ready,
      //    and a concurrent sign-out invalidates an in-flight push subscription.
      let resolveReady!: (reg: typeof registration) => void;
      let swActive = false;
      let resolveSubscribe!: (sub: NonNullable<typeof currentSub>) => void;
      const lateUnsub = vi.fn(async () => {
        currentSub = null;
        return true;
      });
      const delayedReg = {
        get active() {
          return swActive ? {} : null;
        },
        pushManager: {
          getSubscription: vi.fn(async () => currentSub),
          subscribe: vi.fn(
            () =>
              new Promise<NonNullable<typeof currentSub>>((resolve) => {
                resolveSubscribe = resolve;
              }),
          ),
        },
      };
      perm = "default";
      Object.defineProperty(navigator, "serviceWorker", {
        configurable: true,
        value: {
          getRegistration: vi.fn(async () => delayedReg),
          ready: new Promise((resolve) => {
            resolveReady = resolve as typeof resolveReady;
          }),
        },
      });

      const host3 = document.createElement("div");
      document.body.appendChild(host3);
      app = mount(App, { target: host3 });
      await waitFor(() => {
        expect(
          host3.querySelector('button[aria-label="Account settings for Push User"]'),
        ).not.toBeNull();
      });
      (
        host3.querySelector(
          'button[aria-label="Account settings for Push User"]',
        ) as HTMLButtonElement
      ).click();

      await waitFor(() => {
        const prepBtn = Array.from(host3.querySelectorAll("button")).find(
          (btn) => btn.textContent?.trim() === "Preparing...",
        );
        expect(prepBtn).toBeDefined();
        expect(prepBtn!.disabled).toBe(true);
      });

      swActive = true;
      resolveReady(delayedReg as unknown as typeof registration);
      let readyEnableBtn: HTMLButtonElement | undefined;
      await waitFor(() => {
        readyEnableBtn = Array.from(host3.querySelectorAll("button")).find(
          (btn) => btn.textContent?.trim() === "Enable notifications",
        );
        expect(readyEnableBtn).toBeDefined();
        expect(readyEnableBtn!.disabled).toBe(false);
      });

      // Start enabling, then click Sign out while pushManager.subscribe() is still pending.
      readyEnableBtn!.click();
      flushSync();
      const signOutBtn = Array.from(host3.querySelectorAll("button")).find(
        (btn) => btn.textContent?.trim() === "Sign out",
      )!;
      signOutBtn.click();

      await waitFor(() => {
        expect(host3.querySelector("h1")?.textContent).toBe("Sign in");
      });

      currentSub = {
        endpoint: "https://web.push.apple.com/late-after-logout",
        options: { applicationServerKey: null },
        toJSON: () => ({
          endpoint: "https://web.push.apple.com/late-after-logout",
          keys: { p256dh: "BLateKey", auth: "LateAuth" },
        }),
        unsubscribe: lateUnsub,
      };
      resolveSubscribe(currentSub);
      await waitFor(() => {
        expect(lateUnsub).toHaveBeenCalledTimes(1);
      });
      expect(pushSubscriptions).toEqual([]);
      host3.remove();
    } finally {
      if (originalSw) {
        Object.defineProperty(navigator, "serviceWorker", originalSw);
      } else {
        delete (navigator as unknown as Record<string, unknown>).serviceWorker;
      }
      if (originalPm) {
        Object.defineProperty(window, "PushManager", originalPm);
      } else {
        delete (window as unknown as Record<string, unknown>).PushManager;
      }
      if (originalNotif) {
        Object.defineProperty(window, "Notification", originalNotif);
      } else {
        delete (window as unknown as Record<string, unknown>).Notification;
      }
    }
  });

  it("refreshes Notifications on online, ignores stale pre-disable refreshes, shows enrollment errors, and coalesces concurrent logout", async () => {
    currentUser = {
      id: "00000000-0000-0000-0000-000000000031",
      email: "push-edge@example.com",
      name: "Edge User",
      timezone: "UTC",
      createdAt: "2026-04-20T00:00:00Z",
      updatedAt: "2026-04-20T00:00:00.000000Z",
    };
    pushVapidEnabled = true;
    pushVapidPublicKey = "BAECAwQ";
    failPushVapid = true;

    const originalSw = Object.getOwnPropertyDescriptor(navigator, "serviceWorker");
    const originalPm = Object.getOwnPropertyDescriptor(window, "PushManager");
    const originalNotif = Object.getOwnPropertyDescriptor(window, "Notification");

    let currentSub: {
      endpoint: string;
      options: { applicationServerKey: ArrayBuffer | null };
      toJSON: () => { endpoint: string; keys: { p256dh: string; auth: string } };
      unsubscribe: ReturnType<typeof vi.fn>;
    } | null = {
      endpoint: "https://web.push.apple.com/edge-sub",
      options: { applicationServerKey: null },
      toJSON: () => ({
        endpoint: "https://web.push.apple.com/edge-sub",
        keys: { p256dh: "BEdgeKey", auth: "EdgeAuth" },
      }),
      unsubscribe: vi.fn(async () => {
        currentSub = null;
        return true;
      }),
    };
    pushSubscriptions = [
      { endpoint: currentSub.endpoint, createdAt: "2026-12-06T00:00:00Z" },
    ];
    let rejectGetSub = false;
    const registration = {
      active: {},
      pushManager: {
        getSubscription: vi.fn(async () => {
          if (rejectGetSub) {
            throw new Error("push manager failure");
          }
          return currentSub;
        }),
        subscribe: vi.fn(),
      },
    };

    let holdNextSubsGet = false;
    let resolveHeldSubsGet: ((res: Response) => void) | null = null;
    let logoutPostCount = 0;
    let resolveLogoutPost: ((res: Response) => void) | null = null;
    const baseFetch = globalThis.fetch;
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const req = input instanceof Request ? input : new Request(input, init);
        const url = new URL(req.url, window.location.origin);
        if (url.pathname === "/api/push/subscriptions" && req.method === "GET" && holdNextSubsGet) {
          holdNextSubsGet = false;
          return new Promise<Response>((resolve) => {
            resolveHeldSubsGet = resolve;
          });
        }
        if (url.pathname === "/api/auth/logout" && req.method === "POST") {
          logoutPostCount += 1;
          return new Promise<Response>((resolve) => {
            resolveLogoutPost = resolve;
          });
        }
        return baseFetch(input, init);
      }),
    );

    try {
      Object.defineProperty(navigator, "serviceWorker", {
        configurable: true,
        value: {
          getRegistration: vi.fn(async () => registration),
          ready: Promise.resolve(registration),
        },
      });
      Object.defineProperty(window, "PushManager", {
        configurable: true,
        value: function PushManager() {},
      });
      Object.defineProperty(window, "Notification", {
        configurable: true,
        value: {
          permission: "granted" as NotificationPermission,
          requestPermission: vi.fn(async () => "granted" as NotificationPermission),
        },
      });

      const host = document.createElement("div");
      document.body.appendChild(host);
      app = mount(App, { target: host });

      await waitFor(() => {
        expect(
          host.querySelector('button[aria-label="Account settings for Edge User"]'),
        ).not.toBeNull();
      });
      (
        host.querySelector(
          'button[aria-label="Account settings for Edge User"]',
        ) as HTMLButtonElement
      ).click();

      // 1. Opened while VAPID fetch fails -> Notifications hidden, then online refreshes and shows it.
      await waitFor(() => {
        expect(host.querySelector("#account-timezone")).not.toBeNull();
      });
      expect(host.querySelector("#notifications-heading")).toBeNull();

      failPushVapid = false;
      window.dispatchEvent(new Event("online"));
      await waitFor(() => {
        expect(host.textContent).toContain("Notifications are enabled on this device.");
      });

      // 2. Delayed refresh started before Disable must not restore the enabled UI after Disable finishes.
      const staleSnapshot = [...pushSubscriptions];
      holdNextSubsGet = true;
      window.dispatchEvent(new Event("focus"));
      await waitFor(() => {
        expect(resolveHeldSubsGet).not.toBeNull();
      });

      const disableBtn = Array.from(host.querySelectorAll("button")).find(
        (btn) => btn.textContent?.trim() === "Disable",
      )!;
      disableBtn.click();
      await waitFor(() => {
        expect(
          Array.from(host.querySelectorAll("button")).find(
            (btn) => btn.textContent?.trim() === "Enable notifications",
          ),
        ).toBeDefined();
      });

      resolveHeldSubsGet!(jsonResponse(staleSnapshot));
      resolveHeldSubsGet = null;
      await new Promise((r) => setTimeout(r, 25));
      flushSync();
      expect(
        Array.from(host.querySelectorAll("button")).find(
          (btn) => btn.textContent?.trim() === "Enable notifications",
        ),
      ).toBeDefined();

      // 3. Rejecting getSubscription() during Enable surfaces pushError without unhandled rejection.
      rejectGetSub = true;
      const enableBtn = Array.from(host.querySelectorAll("button")).find(
        (btn) => btn.textContent?.trim() === "Enable notifications",
      )!;
      enableBtn.click();
      await waitFor(() => {
        expect(host.textContent).toContain("Could not inspect browser push subscription.");
      });
      rejectGetSub = false;

      unmountApp();
      host.remove();

      // 4. Concurrent auth.logout() calls coalesce to one POST and keep loggingOut true until settled.
      let authRef: AuthStore | null = null;
      const host2 = document.createElement("div");
      document.body.appendChild(host2);
      app = mount(ProviderHarness, {
        target: host2,
        props: {
          provider: "auth",
          onAuth: (store: AuthStore) => {
            authRef = store;
          },
        },
      });
      await waitFor(() => {
        expect(host2.querySelector('[data-user="00000000-0000-0000-0000-000000000031"]')).not.toBeNull();
      });

      const p1 = authRef!.logout();
      const p2 = authRef!.logout();
      expect(p1).toBe(p2);
      expect(authRef!.loggingOut()).toBe(true);

      await waitFor(() => {
        expect(resolveLogoutPost).not.toBeNull();
      });
      expect(logoutPostCount).toBe(1);

      currentUser = null;
      resolveLogoutPost!(jsonResponse({ logoutUrl: null }));
      const [r1, r2] = await Promise.all([p1, p2]);
      expect(r1).toEqual({});
      expect(r2).toEqual({});
      expect(authRef!.loggingOut()).toBe(false);
      host2.remove();
    } finally {
      if (originalSw) {
        Object.defineProperty(navigator, "serviceWorker", originalSw);
      } else {
        delete (navigator as unknown as Record<string, unknown>).serviceWorker;
      }
      if (originalPm) {
        Object.defineProperty(window, "PushManager", originalPm);
      } else {
        delete (window as unknown as Record<string, unknown>).PushManager;
      }
      if (originalNotif) {
        Object.defineProperty(window, "Notification", originalNotif);
      } else {
        delete (window as unknown as Record<string, unknown>).Notification;
      }
    }
  });

  it("serializes auth mutations under Web Locks/fallback, bounds stalled login, and distinguishes same-user revalidation from replacement login during logout", async () => {
    const userA = {
      id: "00000000-0000-0000-0000-000000000041",
      email: "lock-a@example.com",
      name: "Lock A",
      timezone: "UTC",
      createdAt: "2026-04-20T00:00:00Z",
      updatedAt: "2026-04-20T00:00:00.000000Z",
    };
    const userB = {
      id: "00000000-0000-0000-0000-000000000042",
      email: "lock-b@example.com",
      name: "Lock B",
      timezone: "UTC",
      createdAt: "2026-04-20T00:00:00Z",
      updatedAt: "2026-04-20T00:00:00.000000Z",
    };

    const originalLocks = Object.getOwnPropertyDescriptor(navigator, "locks");
    const originalLocation = window.location;
    const assignMock = vi.fn();
    Object.defineProperty(window, "location", {
      configurable: true,
      value: {
        ...originalLocation,
        origin: originalLocation.origin,
        assign: assignMock,
      },
    });

    const events: string[] = [];
    let holdLogin = false;
    let resolveLogin: ((res: Response) => void) | null = null;
    let stallLogin = false;
    let logoutUrlToReturn: string | null = null;
    const baseFetch = globalThis.fetch;

    const { createAuthStore } = await import("./lib/auth.svelte");

    try {
      // 1. Web Locks serialization: overlapping login and logout execute sequentially and release on failure.
      let lockActive = false;
      let lockOverlap = false;
      let webLockCalls = 0;
      let lockQueue = Promise.resolve();
      Object.defineProperty(navigator, "locks", {
        configurable: true,
        value: {
          request: async <R,>(
            _name: string,
            optionsOrCb: unknown,
            maybeCb?: () => Promise<R>,
          ): Promise<R> => {
            webLockCalls += 1;
            const cb = (
              typeof optionsOrCb === "function" ? optionsOrCb : maybeCb
            ) as () => Promise<R>;
            const prev = lockQueue;
            let release!: () => void;
            lockQueue = new Promise<void>((resolve) => {
              release = resolve;
            });
            await prev;
            if (lockActive) lockOverlap = true;
            lockActive = true;
            try {
              return await cb();
            } finally {
              lockActive = false;
              release();
            }
          },
        },
      });

      vi.stubGlobal(
        "fetch",
        vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
          const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
          const method = (init?.method ?? (input instanceof Request ? input.method : "GET")).toUpperCase();
          if (url.endsWith("/api/auth/login") && method === "POST") {
            events.push("login:start");
            if (stallLogin) {
              return new Promise<Response>(() => {});
            }
            if (holdLogin) {
              const res = await new Promise<Response>((resolve) => {
                resolveLogin = resolve;
              });
              events.push("login:end");
              return res;
            }
            events.push("login:end");
            return jsonResponse(userA);
          }
          if (url.endsWith("/api/auth/logout") && method === "POST") {
            events.push("logout:start");
            const res = jsonResponse({ logoutUrl: logoutUrlToReturn });
            events.push("logout:end");
            return res;
          }
          return baseFetch(input, init);
        }),
      );

      const store = createAuthStore({ mutationTimeoutMs: 500 });
      const stop = store.start();
      const tab2Store = createAuthStore({ mutationTimeoutMs: 500 });
      const stopTab2 = tab2Store.start();
      await waitFor(() => expect(store.ready()).toBe(true));
      await waitFor(() => expect(tab2Store.ready()).toBe(true));

      holdLogin = true;
      const loginP = store.login({ email: userA.email, password: "password123" });
      await waitFor(() => expect(resolveLogin).not.toBeNull());
      // Second tab initiates logout while Tab 1 holds the shared Web Lock for login.
      const logoutP = tab2Store.logout();
      await new Promise((r) => setTimeout(r, 10));
      // Logout must still be queued behind login under Web Locks.
      expect(events).toEqual(["login:start"]);
      resolveLogin!(jsonResponse(userA));
      await Promise.all([loginP, logoutP]);
      expect(events).toEqual(["login:start", "login:end", "logout:start", "logout:end"]);
      expect(lockOverlap).toBe(false);
      expect(webLockCalls).toBeGreaterThanOrEqual(2);
      stopTab2();

      // 2. Fallback chain (no navigator.locks): stalled login times out and releases lock for subsequent logout.
      delete (navigator as unknown as Record<string, unknown>).locks;
      const timeoutStore = createAuthStore({ mutationTimeoutMs: 40 });
      const stopTimeout = timeoutStore.start();
      await waitFor(() => expect(timeoutStore.ready()).toBe(true));
      holdLogin = false;
      stallLogin = true;
      const stalledRes = await timeoutStore.login({
        email: userA.email,
        password: "password123",
      });
      expect(stalledRes.error).toContain("Could not reach the server");
      stallLogin = false;
      const afterStallLogout = await timeoutStore.logout();
      expect(afterStallLogout).toEqual({});
      stopTimeout();

      // 3. Mid-logout 401 followed by same-user edge-auth revalidation must NOT abort logout or skip SSO redirect.
      currentUser = userA;
      await store.revalidate();
      expect(store.user()?.id).toBe(userA.id);

      let resolveSsoLogout: ((res: Response) => void) | null = null;
      vi.stubGlobal(
        "fetch",
        vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
          const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
          const method = (init?.method ?? (input instanceof Request ? input.method : "GET")).toUpperCase();
          if (url.endsWith("/api/auth/logout") && method === "POST") {
            return new Promise<Response>((resolve) => {
              resolveSsoLogout = resolve;
            });
          }
          if (url.endsWith("/api/auth/me")) {
            return jsonResponse(userA);
          }
          return baseFetch(input, init);
        }),
      );

      const ssoLogoutP = store.logout();
      await waitFor(() => expect(resolveSsoLogout).not.toBeNull());
      // Transient 401 clears currentUser mid-logout, then edge-auth revalidate restores userA.
      store.markUnauthorized();
      expect(store.user()).toBeNull();
      await store.revalidate();
      expect(store.user()?.id).toBe(userA.id);

      resolveSsoLogout!(jsonResponse({ logoutUrl: "/oauth2/sign_out" }));
      await ssoLogoutP;
      expect(store.user()).toBeNull();
      expect(assignMock).toHaveBeenCalledTimes(1);
      expect(assignMock.mock.calls[0]?.[0]).toContain("/oauth2/sign_out");

      // 4. Different-user switch arriving while logout is in flight MUST abort post-success teardown and SSO redirect.
      assignMock.mockClear();
      currentUser = userA;
      await store.revalidate();
      expect(store.user()?.id).toBe(userA.id);

      let resolveSwitchLogout: ((res: Response) => void) | null = null;
      vi.stubGlobal(
        "fetch",
        vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
          const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
          const method = (init?.method ?? (input instanceof Request ? input.method : "GET")).toUpperCase();
          if (url.endsWith("/api/auth/logout") && method === "POST") {
            return new Promise<Response>((resolve) => {
              resolveSwitchLogout = resolve;
            });
          }
          if (url.endsWith("/api/auth/me")) {
            return jsonResponse(userB);
          }
          return baseFetch(input, init);
        }),
      );

      const switchedLogoutP = store.logout();
      await waitFor(() => expect(resolveSwitchLogout).not.toBeNull());
      // Account switches to userB while userA's logout POST is in flight.
      await store.revalidate();
      expect(store.user()?.id).toBe(userB.id);

      resolveSwitchLogout!(jsonResponse({ logoutUrl: "/oauth2/sign_out" }));
      await switchedLogoutP;
      expect(store.user()?.id).toBe(userB.id);
      expect(assignMock).not.toHaveBeenCalled();

      // 5. Idempotent logout retries once on transport drop so explicit sign-out still completes local teardown.
      let retryLogoutAttempts = 0;
      vi.stubGlobal(
        "fetch",
        vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
          const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
          const method = (init?.method ?? (input instanceof Request ? input.method : "GET")).toUpperCase();
          if (url.endsWith("/api/auth/logout") && method === "POST") {
            retryLogoutAttempts += 1;
            if (retryLogoutAttempts === 1) {
              throw new TypeError("network drop after server commit");
            }
            return jsonResponse({ logoutUrl: null });
          }
          if (url.endsWith("/api/app")) {
            return jsonResponse({
              registrationOpen: false,
              cloudflareAccessEnabled: false,
              forwardAuthEnabled: false,
              uploadsEnabled: false,
            });
          }
          return baseFetch(input, init);
        }),
      );
      const retryRes = await store.logout();
      expect(retryRes.error).toBeUndefined();
      expect(retryLogoutAttempts).toBe(2);
      expect(store.user()).toBeNull();

      // 6. deleteUserOfflineDatabase resolves within timeout when IndexedDB deleteDatabase never fires events.
      const { deleteUserOfflineDatabase } = await import("./lib/offline/storage");
      const origIdb = globalThis.indexedDB;
      Object.defineProperty(globalThis, "indexedDB", {
        configurable: true,
        value: {
          deleteDatabase: () => ({}),
        },
      });
      try {
        await deleteUserOfflineDatabase("stalled-user", 20);
      } finally {
        Object.defineProperty(globalThis, "indexedDB", {
          configurable: true,
          value: origIdb,
        });
      }

      // 7. Same-user bootstrap refresh during awaited confirmed-logout teardown
      //    (e.g. edge-auth /api/auth/me before SSO redirect) must NOT restore
      //    the signing-out snapshot or skip logoutUrl; a different user MUST
      //    still abort teardown and skip logoutUrl.
      assignMock.mockClear();
      let meUserDuringTeardown: User = userA;
      vi.stubGlobal(
        "fetch",
        vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
          const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
          const method = (init?.method ?? (input instanceof Request ? input.method : "GET")).toUpperCase();
          if (url.endsWith("/api/auth/logout") && method === "POST") {
            return jsonResponse({ logoutUrl: "/oauth2/sign_out" });
          }
          if (url.endsWith("/api/auth/me")) {
            return jsonResponse(meUserDuringTeardown);
          }
          return baseFetch(input, init);
        }),
      );
      await store.revalidate();
      expect(store.user()?.id).toBe(userA.id);

      let finishIdbDelete: (() => void) | null = null;
      Object.defineProperty(globalThis, "indexedDB", {
        configurable: true,
        value: {
          deleteDatabase: () => {
            const req: { onsuccess?: () => void } = {};
            finishIdbDelete = () => req.onsuccess?.();
            return req;
          },
        },
      });
      try {
        // 7a: Same-user refresh during teardown does not restore userA or skip redirect.
        const sameUserTeardownP = store.logout();
        await waitFor(() => expect(finishIdbDelete).not.toBeNull());
        expect(localStorage.getItem("home-app:auth:v1")).toBeNull();
        await store.revalidate();
        expect(store.user()).toBeNull();
        expect(localStorage.getItem("home-app:auth:v1")).toBeNull();
        finishIdbDelete!();
        finishIdbDelete = null;
        await sameUserTeardownP;
        expect(assignMock).toHaveBeenCalledTimes(1);
        expect(assignMock.mock.calls[0]?.[0]).toContain("/oauth2/sign_out");

        // 7b: Replacement userB arriving during teardown DOES abort teardown & redirect.
        assignMock.mockClear();
        meUserDuringTeardown = userA;
        await store.revalidate();
        expect(store.user()?.id).toBe(userA.id);
        const diffUserTeardownP = store.logout();
        await waitFor(() => expect(finishIdbDelete).not.toBeNull());
        meUserDuringTeardown = userB;
        await store.revalidate();
        expect(store.user()?.id).toBe(userB.id);
        finishIdbDelete!();
        finishIdbDelete = null;
        await diffUserTeardownP;
        expect(store.user()?.id).toBe(userB.id);
        expect(assignMock).not.toHaveBeenCalled();

        // 7c: Cross-tab snapshot switch to userB during teardown aborts redirect even without in-tab revalidate.
        assignMock.mockClear();
        meUserDuringTeardown = userA;
        await store.revalidate();
        expect(store.user()?.id).toBe(userA.id);
        const crossTabTeardownP = store.logout();
        await waitFor(() => expect(finishIdbDelete).not.toBeNull());
        localStorage.setItem(
          "home-app:auth:v1",
          JSON.stringify({
            user: userB,
            registrationOpen: false,
            cloudflareAccessEnabled: false,
            forwardAuthEnabled: true,
            uploadsEnabled: false,
          }),
        );
        finishIdbDelete!();
        finishIdbDelete = null;
        await crossTabTeardownP;
        expect(assignMock).not.toHaveBeenCalled();
      } finally {
        Object.defineProperty(globalThis, "indexedDB", {
          configurable: true,
          value: origIdb,
        });
      }

      stop();
    } finally {
      if (originalLocks) {
        Object.defineProperty(navigator, "locks", originalLocks);
      } else {
        delete (navigator as unknown as Record<string, unknown>).locks;
      }
      Object.defineProperty(window, "location", {
        configurable: true,
        value: originalLocation,
      });
    }
  });
});
