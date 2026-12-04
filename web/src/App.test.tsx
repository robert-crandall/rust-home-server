import { render } from "@solidjs/web";
import { flush } from "solid-js";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import themeScript from "../public/theme.js?raw";
import { App } from "./App";
import type { ApiToken, User } from "./lib/api/client";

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
    flush();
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
  flush();
}

describe("Rust Home Server SPA foundation", () => {
  let currentUser: User | null;
  let registrationOpen: boolean;
  let cloudflareAccessEnabled: boolean;
  let forwardAuthEnabled: boolean;
  let simulateEdgeRedirect: boolean;
  let logoutUrl: string | null;
  let tokens: ApiToken[];
  let tokenLoads: number;
  let failAppBootstrap: boolean;
  let failLoginNetwork: boolean;
  let failTokenLoad: boolean;
  let pendingTokenLoad: ((res: Response) => void) | null;
  let dropCreatedTokenResponse: boolean;
  let failLogoutStatus: boolean;
  let dispose: (() => void) | undefined;

  beforeEach(() => {
    currentUser = null;
    registrationOpen = true;
    cloudflareAccessEnabled = false;
    forwardAuthEnabled = false;
    simulateEdgeRedirect = false;
    logoutUrl = null;
    tokens = [];
    tokenLoads = 0;
    failAppBootstrap = false;
    failLoginNetwork = false;
    failTokenLoad = false;
    pendingTokenLoad = null;
    dropCreatedTokenResponse = false;
    failLogoutStatus = false;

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
        });
      }

      if (url.pathname === "/api/auth/me" && method === "GET") {
        if (simulateEdgeRedirect) {
          return new Response(null, { status: 302, headers: { Location: "/oauth2/start" } });
        }
        if (!currentUser) {
          return jsonResponse({ error: "authentication required" }, 401);
        }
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
          createdAt: "2026-04-20T00:00:00Z",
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
          createdAt: "2026-04-20T00:00:00Z",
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
        const created = {
          id: "00000000-0000-0000-0000-000000000099",
          name: body.name,
          last4: "a1b2",
          createdAt: "2026-04-20T00:00:00Z",
          token: "pat_00000000-0000-0000-0000-000000000099_secret_a1b2",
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

      return jsonResponse({ error: `unhandled ${method} ${url.pathname}` }, 404);
    });
  });

  afterEach(() => {
    dispose?.();
    dispose = undefined;
    vi.restoreAllMocks();
  });

  it("registers an account and lands in the app shell", async () => {
    const host = document.createElement("div");
    document.body.appendChild(host);
    dispose = render(() => <App />, host);

    await waitFor(() => {
      expect(host.querySelector("h1")?.textContent).toBe("Sign in");
    });

    const toggle = Array.from(host.querySelectorAll("button")).find((btn) =>
      btn.textContent?.includes("Need an account? Create one"),
    );
    expect(toggle).toBeDefined();
    toggle!.click();
    flush();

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
        "Ready for Rust Home Server",
      );
      expect(host.textContent).toContain("Signed in as Bob");
    });
  });

  it("shows inline alert when sign-in credentials are rejected", async () => {
    const host = document.createElement("div");
    document.body.appendChild(host);
    dispose = render(() => <App />, host);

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
      expect(alert?.textContent).toBe("invalid email or password");
    });
  });

  it("opens AI & API access on the settings page from the user profile, supports mint/revoke, theme switch, and sign-out", async () => {
    currentUser = {
      id: "00000000-0000-0000-0000-000000000001",
      email: "alice@example.com",
      name: "Alice",
      createdAt: "2026-04-20T00:00:00Z",
    };

    const host = document.createElement("div");
    document.body.appendChild(host);
    dispose = render(() => <App />, host);

    await waitFor(() => {
      expect(host.querySelector("h1")?.textContent).toBe(
        "Ready for Rust Home Server",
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
    flush();
    expect(document.documentElement.dataset.theme).toBe("dark");

    themeSelect.value = "light";
    themeSelect.dispatchEvent(new Event("change", { bubbles: true }));
    flush();
    expect(document.documentElement.dataset.theme).toBe("light");

    themeSelect.value = "system";
    themeSelect.dispatchEvent(new Event("change", { bubbles: true }));
    flush();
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
      "rust-home-server-mcp",
    );
    host
      .querySelector("form")!
      .dispatchEvent(new SubmitEvent("submit", { bubbles: true, cancelable: true }));

    await waitFor(() => {
      expect(host.textContent).toContain(
        "pat_00000000-0000-0000-0000-000000000099_secret_a1b2",
      );
      expect(host.querySelector(".token-name")?.textContent).toBe(
        "rust-home-server-mcp",
      );
    });

    // Without navigator.clipboard (plain HTTP LAN), no dead Copy button renders.
    expect(
      Array.from(host.querySelectorAll("button")).find(
        (btn) => btn.textContent === "Copy",
      ),
    ).toBeUndefined();

    // Leaving and re-entering Settings restores focus and clears the shown-once secret.
    const backBtn = Array.from(host.querySelectorAll("button")).find(
      (btn) => btn.textContent === "Back",
    );
    backBtn!.click();
    await waitFor(() => {
      expect(host.querySelector("h1")?.textContent).toBe(
        "Ready for Rust Home Server",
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
          "rust-home-server-mcp",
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
            (btn) => btn.textContent === "Copy",
          ),
        ).toBeDefined();
      });

      const copyBtn = Array.from(host.querySelectorAll("button")).find(
        (btn) => btn.textContent === "Copy",
      )!;
      copyBtn.click();
      await waitFor(() => {
        expect(host.textContent).toContain(
          "Copy failed - select and copy the token manually.",
        );
      });

      copyBtn.click();
      await waitFor(() => {
        expect(copyBtn.textContent).toBe("Copied");
      });
    } finally {
      Object.defineProperty(navigator, "clipboard", {
        configurable: true,
        value: originalClipboard,
      });
    }

    const revokeBtns = Array.from(host.querySelectorAll("button")).filter(
      (btn) => btn.textContent === "Revoke",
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
      (btn) => btn.textContent === "Sign out",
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
    dispose = render(() => <App />, host);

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
        "Ready for Rust Home Server",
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
        (btn) => btn.textContent === "Refresh",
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
      (btn) => btn.textContent === "Sign out",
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
      createdAt: "2026-04-20T00:00:00Z",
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
    dispose = render(() => <App />, host);

    await waitFor(() => {
      expect(host.querySelector("h1")?.textContent).toBe(
        "Ready for Rust Home Server",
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
        (btn) => btn.textContent === "Refresh",
      )!;

    // Start a slow refresh, then revoke before that stale GET resolves.
    pendingTokenLoad = () => {};
    refreshBtn().click();

    const resolveStaleGet = pendingTokenLoad!;
    pendingTokenLoad = null;

    const revokeBtn = Array.from(host.querySelectorAll("button")).find(
      (btn) => btn.textContent === "Revoke",
    );
    revokeBtn!.click();
    await waitFor(() => {
      expect(host.querySelector(".token-name")).toBeNull();
    });

    resolveStaleGet(jsonResponse([initialToken]));
    await new Promise((resolve) => setTimeout(resolve, 30));
    flush();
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
    flush();
    expect(
      Array.from(host.querySelectorAll(".token-name")).map((el) => el.textContent),
    ).toEqual(["fresh-token"]);
  });

  it("shows Cloudflare Access login link when enabled and redirects to logoutUrl on sign-out", async () => {
    cloudflareAccessEnabled = true;

    const host = document.createElement("div");
    document.body.appendChild(host);
    dispose = render(() => <App />, host);

    await waitFor(() => {
      const link = host.querySelector(
        'a[href="/cdn-cgi/access/login"]',
      ) as HTMLAnchorElement | null;
      expect(link?.textContent).toBe("Sign in with Cloudflare Access");
    });

    dispose();
    host.remove();

    currentUser = {
      id: "00000000-0000-0000-0000-000000000003",
      email: "cf@example.com",
      name: "cf",
      createdAt: "2026-04-20T00:00:00Z",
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
      dispose = render(() => <App />, host2);

      await waitFor(() => {
        expect(host2.textContent).toContain("Signed in as cf");
      });

      const signOutBtn = Array.from(host2.querySelectorAll("button")).find(
        (btn) => btn.textContent === "Sign out",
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
    dispose = render(() => <App />, host);

    await waitFor(() => {
      const link = host.querySelector('a[href="/api/auth/reauth"]') as HTMLAnchorElement | null;
      expect(link?.textContent).toBe("Sign in with Google");
      expect(host.querySelector("form")).toBeNull();
    });

    dispose();
    host.remove();

    currentUser = {
      id: "00000000-0000-0000-0000-000000000004",
      email: "lan@example.com",
      name: "lan",
      createdAt: "2026-04-20T00:00:00Z",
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
      dispose = render(() => <App />, host2);

      await waitFor(() => {
        expect(host2.textContent).toContain("Signed in as lan");
      });

      const signOutBtn = Array.from(host2.querySelectorAll("button")).find(
        (btn) => btn.textContent === "Sign out",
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
    dispose = render(() => <App />, host);

    await waitFor(() => {
      const link = host.querySelector('a[href="/api/auth/reauth"]') as HTMLAnchorElement | null;
      expect(link?.textContent).toBe("Sign in again");
      expect(host.textContent).not.toContain("Cloudflare Access");
      expect(host.querySelector("form")).toBeNull();
    });
  });

  it("renders the household avatar image when avatarUrl is set and initials fallback otherwise", async () => {
    currentUser = {
      id: "00000000-0000-0000-0000-000000000010",
      email: "alice@example.com",
      name: "Alice Smith",
      avatarUrl: "/api/users/00000000-0000-0000-0000-000000000010/avatar?v=42",
      createdAt: "2026-04-20T00:00:00Z",
    };

    const host = document.createElement("div");
    document.body.appendChild(host);
    dispose = render(() => <App />, host);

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
      expect(host.querySelector(".user-avatar-fallback")?.textContent).toBe("AS");
    });

    dispose();
    host.remove();

    currentUser = {
      id: "00000000-0000-0000-0000-000000000011",
      email: "alex@example.com",
      name: "Alex Rivera",
      avatarUrl: null,
      createdAt: "2026-04-20T00:00:00Z",
    };

    const host2 = document.createElement("div");
    document.body.appendChild(host2);
    dispose = render(() => <App />, host2);

    await waitFor(() => {
      expect(host2.querySelector(".user-avatar")).toBeNull();
      expect(host2.querySelector(".user-avatar-fallback")?.textContent).toBe("AR");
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
      dispose = render(() => <App />, host);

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
      dispose();
      dispose = undefined;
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
});
