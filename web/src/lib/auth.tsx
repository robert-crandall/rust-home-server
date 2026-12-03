import type { JSX } from "@solidjs/web";
import {
  createContext,
  createSignal,
  onSettled,
  useContext,
  type Accessor,
} from "solid-js";
import {
  api,
  isCloudflareAccessRedirect,
  type LoginRequest,
  type RegisterRequest,
  type User,
} from "./api/client";
import { clearUserReadCache, deleteUserOfflineDatabase } from "./offline/storage";

const AUTH_SNAPSHOT_KEY = "rust-home-server:auth:v1";
const AUTH_CHANNEL_NAME = "rust-home-server:auth";

interface AuthSnapshot {
  user: User;
  registrationOpen: boolean;
  cloudflareAccessEnabled: boolean;
  forwardAuthEnabled: boolean;
}

function readAuthSnapshot(): AuthSnapshot | null {
  try {
    if (typeof localStorage === "undefined") return null;
    const raw = localStorage.getItem(AUTH_SNAPSHOT_KEY);
    if (!raw) return null;
    const parsed = JSON.parse(raw) as Partial<AuthSnapshot>;
    if (
      parsed &&
      parsed.user &&
      typeof parsed.user.id === "string" &&
      typeof parsed.user.email === "string"
    ) {
      return {
        user: parsed.user,
        registrationOpen: Boolean(parsed.registrationOpen),
        cloudflareAccessEnabled: Boolean(parsed.cloudflareAccessEnabled),
        forwardAuthEnabled: Boolean(parsed.forwardAuthEnabled),
      };
    }
  } catch {
    // Ignore malformed or restricted storage.
  }
  return null;
}

function writeAuthSnapshot(snapshot: AuthSnapshot): void {
  try {
    if (typeof localStorage === "undefined") return;
    localStorage.setItem(AUTH_SNAPSHOT_KEY, JSON.stringify(snapshot));
  } catch {
    // Best-effort persistence.
  }
}

function clearAuthSnapshot(): void {
  try {
    if (typeof localStorage === "undefined") return;
    localStorage.removeItem(AUTH_SNAPSHOT_KEY);
  } catch {
    // Ignore restricted storage.
  }
}

function requestPersistentStorage(): void {
  if (typeof navigator === "undefined") return;
  try {
    void navigator.storage?.persist?.().catch(() => {});
  } catch {
    // Ignore on non-secure origins or browsers without StorageManager.
  }
}

export interface AuthStore {
  ready: Accessor<boolean>;
  verified: Accessor<boolean>;
  user: Accessor<User | null>;
  registrationOpen: Accessor<boolean>;
  cloudflareAccessEnabled: Accessor<boolean>;
  forwardAuthEnabled: Accessor<boolean>;
  cfAccessExpired: Accessor<boolean>;
  markCfAccessExpired: () => void;
  markUnauthorized: () => void;
  revalidate: () => Promise<void>;
  login: (input: LoginRequest) => Promise<{ error?: string }>;
  register: (input: RegisterRequest) => Promise<{ error?: string }>;
  logout: () => Promise<{ error?: string }>;
}

const AuthContext = createContext<AuthStore>();

export function AuthProvider(props: { children: JSX.Element }) {
  const initialSnapshot = readAuthSnapshot();
  const [ready, setReady] = createSignal(initialSnapshot !== null);
  const [verified, setVerified] = createSignal(false);
  const [user, setUserSignal] = createSignal<User | null>(
    initialSnapshot?.user ?? null,
  );
  const [registrationOpen, setRegistrationOpenSignal] = createSignal(
    initialSnapshot?.registrationOpen ?? false,
  );
  const [cloudflareAccessEnabled, setCloudflareAccessEnabledSignal] =
    createSignal(initialSnapshot?.cloudflareAccessEnabled ?? false);
  const [forwardAuthEnabled, setForwardAuthEnabledSignal] = createSignal(
    initialSnapshot?.forwardAuthEnabled ?? false,
  );
  const [cfAccessExpired, setCfAccessExpired] = createSignal(false);

  // Plain JS mirrors keep async logic independent of Solid 2.0 batched signal reads.
  let currentUser: User | null = initialSnapshot?.user ?? null;
  let currentRegistrationOpen = initialSnapshot?.registrationOpen ?? false;
  let currentCloudflareAccessEnabled =
    initialSnapshot?.cloudflareAccessEnabled ?? false;
  let currentForwardAuthEnabled = initialSnapshot?.forwardAuthEnabled ?? false;
  let authGeneration = 0;
  let authChannel: BroadcastChannel | null = null;

  function persistIfSignedIn() {
    if (!currentUser) return;
    writeAuthSnapshot({
      user: currentUser,
      registrationOpen: currentRegistrationOpen,
      cloudflareAccessEnabled: currentCloudflareAccessEnabled,
      forwardAuthEnabled: currentForwardAuthEnabled,
    });
  }

  function applyUser(next: User | null, isServerVerified = false) {
    const prevId = currentUser?.id ?? null;
    if (prevId && next && prevId !== next.id) {
      // User switched on a shared device: drop previous read cache only so
      // any unsynced outbox items in the previous user's DB are not destroyed.
      void clearUserReadCache(prevId);
    }
    currentUser = next;
    setUserSignal(next);
    setVerified(Boolean(next && isServerVerified));
    if (next) {
      setCfAccessExpired(false);
      persistIfSignedIn();
      requestPersistentStorage();
    }
  }

  function applyAppFlags(regOpen: boolean, cfEnabled: boolean, faEnabled: boolean) {
    currentRegistrationOpen = regOpen;
    currentCloudflareAccessEnabled = cfEnabled;
    currentForwardAuthEnabled = faEnabled;
    setRegistrationOpenSignal(regOpen);
    setCloudflareAccessEnabledSignal(cfEnabled);
    setForwardAuthEnabledSignal(faEnabled);
    persistIfSignedIn();
  }

  function broadcastAuthEvent(type: "logout" | "unauthorized", userId: string | null) {
    try {
      authChannel?.postMessage({ type, userId });
    } catch {
      // BroadcastChannel is best-effort.
    }
  }

  function handleUnauthorized(fromBroadcast = false) {
    authGeneration += 1;
    const prevId = currentUser?.id ?? null;
    if (prevId !== null && readAuthSnapshot()?.user.id === prevId) {
      clearAuthSnapshot();
    }
    if (prevId) {
      // Keep the per-user outbox intact on 401 so an expired 30-day session
      // never silently destroys unsynced writes.
      void clearUserReadCache(prevId);
    }
    currentUser = null;
    setUserSignal(null);
    setVerified(false);
    setCfAccessExpired(false);
    if (!fromBroadcast) {
      broadcastAuthEvent("unauthorized", prevId);
    }
  }

  function markCfAccessExpired() {
    setVerified(false);
    setCfAccessExpired(true);
  }

  function markUnauthorized() {
    handleUnauthorized(false);
  }

  async function refreshBootstrap() {
    const gen = ++authGeneration;
    const [appRes, meRes] = await Promise.allSettled([
      api.GET("/api/app"),
      api.GET("/api/auth/me"),
    ]);

    if (gen !== authGeneration) {
      setReady(true);
      return;
    }

    if (appRes.status === "fulfilled") {
      if (isCloudflareAccessRedirect(appRes.value.response)) {
        setVerified(false);
        setCfAccessExpired(true);
      } else if (appRes.value.data) {
        applyAppFlags(
          appRes.value.data.registrationOpen,
          appRes.value.data.cloudflareAccessEnabled,
          Boolean(appRes.value.data.forwardAuthEnabled),
        );
      }
    }

    if (meRes.status === "fulfilled") {
      const { data, response } = meRes.value;
      if (isCloudflareAccessRedirect(response)) {
        setVerified(false);
        setCfAccessExpired(true);
      } else if (data) {
        applyUser(data, true);
      } else if (response?.status === 401) {
        handleUnauthorized(false);
      }
      // On 5xx/408/425/429 keep any hydrated cached user intact.
    }
    // On network rejection (TypeError) keep any hydrated cached user intact.

    setReady(true);
  }

  onSettled(() => {
    if (typeof BroadcastChannel !== "undefined") {
      try {
        authChannel = new BroadcastChannel(AUTH_CHANNEL_NAME);
        authChannel.onmessage = (event: MessageEvent) => {
          const msg = event.data as
            | { type?: string; userId?: string | null }
            | undefined;
          if (msg?.type === "logout" || msg?.type === "unauthorized") {
            if (currentUser && msg.userId === currentUser.id) {
              handleUnauthorized(true);
            } else if (msg.type === "logout" && currentUser) {
              void refreshBootstrap();
            }
          }
        };
      } catch {
        authChannel = null;
      }
    }

    const onOnline = () => {
      void refreshBootstrap();
    };
    const onVisibility = () => {
      if (document.visibilityState === "visible") {
        void refreshBootstrap();
      }
    };
    const onPageShow = (event: PageTransitionEvent) => {
      if (event.persisted) {
        void refreshBootstrap();
      }
    };

    window.addEventListener("online", onOnline);
    document.addEventListener("visibilitychange", onVisibility);
    window.addEventListener("pageshow", onPageShow);

    void refreshBootstrap();

    return () => {
      window.removeEventListener("online", onOnline);
      document.removeEventListener("visibilitychange", onVisibility);
      window.removeEventListener("pageshow", onPageShow);
      authChannel?.close();
      authChannel = null;
    };
  });

  async function login(input: LoginRequest): Promise<{ error?: string }> {
    try {
      const { data, error, response } = await api.POST("/api/auth/login", {
        body: input,
      });
      if (isCloudflareAccessRedirect(response)) {
        setCfAccessExpired(true);
        return { error: "Session expired. Reload to sign in." };
      }
      if (error || !data) {
        return { error: error?.error ?? "Unable to sign in." };
      }
      authGeneration += 1;
      applyUser(data, true);
      return {};
    } catch {
      return { error: "Could not reach the server to sign in." };
    }
  }

  async function register(input: RegisterRequest): Promise<{ error?: string }> {
    let created: User;
    try {
      const { data, error, response } = await api.POST("/api/auth/register", {
        body: input,
      });
      if (isCloudflareAccessRedirect(response)) {
        setCfAccessExpired(true);
        return { error: "Session expired. Reload to sign in." };
      }
      if (error || !data) {
        return { error: error?.error ?? "Unable to create account." };
      }
      created = data;
    } catch {
      return { error: "Could not reach the server to create your account." };
    }
    authGeneration += 1;
    applyUser(created, true);
    try {
      const appRes = await api.GET("/api/app");
      if (appRes.data) {
        applyAppFlags(
          appRes.data.registrationOpen,
          appRes.data.cloudflareAccessEnabled,
          Boolean(appRes.data.forwardAuthEnabled),
        );
      }
    } catch {
      // Optional post-register bootstrap refresh; keep the signed-in session active.
    }
    return {};
  }

  async function logout(): Promise<{ error?: string }> {
    const signingOutUserId = currentUser?.id ?? null;
    let logoutUrl: string | null | undefined;
    try {
      const { data, error, response } = await api.POST("/api/auth/logout");
      if (error || !response.ok) {
        return { error: error?.error ?? "Unable to sign out." };
      }
      logoutUrl = data?.logoutUrl;
    } catch {
      return { error: "Could not reach the server to sign out." };
    }
    authGeneration += 1;
    clearAuthSnapshot();
    if (signingOutUserId) {
      await deleteUserOfflineDatabase(signingOutUserId);
    }
    currentUser = null;
    setUserSignal(null);
    setVerified(false);
    setCfAccessExpired(false);
    broadcastAuthEvent("logout", signingOutUserId);
    if (logoutUrl) {
      if (logoutUrl === "/oauth2/sign_out") {
        // Pause on the proxy sign-in button page after clearing the shared cookie,
        // preserving the current app origin so signing back in returns here rather
        // than landing on auth.crandalls.cloud/.
        const origin = window.location.origin;
        const signInTarget = `${origin}/oauth2/sign_in?rd=${encodeURIComponent(`${origin}/`)}`;
        window.location.assign(`${logoutUrl}?rd=${encodeURIComponent(signInTarget)}`);
      } else {
        window.location.assign(logoutUrl);
      }
      return {};
    }
    try {
      const appRes = await api.GET("/api/app");
      if (appRes.data) {
        applyAppFlags(
          appRes.data.registrationOpen,
          appRes.data.cloudflareAccessEnabled,
          Boolean(appRes.data.forwardAuthEnabled),
        );
      }
    } catch {
      // Optional post-logout bootstrap refresh.
    }
    return {};
  }

  const store: AuthStore = {
    ready,
    verified,
    user,
    registrationOpen,
    cloudflareAccessEnabled,
    forwardAuthEnabled,
    cfAccessExpired,
    markCfAccessExpired,
    markUnauthorized,
    revalidate: refreshBootstrap,
    login,
    register,
    logout,
  };

  return <AuthContext value={store}>{props.children}</AuthContext>;
}

export function useAuth(): AuthStore {
  const store = useContext(AuthContext);
  if (!store) {
    throw new Error("useAuth must be used inside <AuthProvider>");
  }
  return store;
}
