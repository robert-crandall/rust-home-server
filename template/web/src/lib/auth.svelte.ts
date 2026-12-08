import { getContext, setContext } from "svelte";
import {
  api,
  isCloudflareAccessRedirect,
  type LoginRequest,
  type RegisterRequest,
  type UpdateMeRequest,
  type User,
} from "./api/client";
import { clearUserReadCache, deleteUserOfflineDatabase } from "./offline/storage";
import {
  captureDeviceSubscription,
  cleanupForeignDevicePushSubscription,
  invalidateDevicePushSubscription,
  runWithAbortTimeout,
  withNamedLock,
} from "./push";
import { createSignal, type Accessor } from "./reactive.svelte";

const AUTH_SNAPSHOT_KEY = "home-app:auth:v1";
const AUTH_CHANNEL_NAME = "home-app:auth";
const AUTH_LOCK_NAME = "home-app:auth-mutation";
const AUTH_MUTATION_TIMEOUT_MS = 15_000;
const AUTH_CONTEXT_KEY = Symbol("home-app:auth-context");

function withAuthLock<T>(fn: () => Promise<T>): Promise<T> {
  return withNamedLock(AUTH_LOCK_NAME, fn);
}

interface AuthSnapshot {
  user: User;
  registrationOpen: boolean;
  cloudflareAccessEnabled: boolean;
  forwardAuthEnabled: boolean;
  uploadsEnabled: boolean;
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
      const timezone =
        typeof parsed.user.timezone === "string" && parsed.user.timezone.trim()
          ? parsed.user.timezone
          : "UTC";
      const updatedAt =
        typeof parsed.user.updatedAt === "string" && parsed.user.updatedAt.trim()
          ? parsed.user.updatedAt
          : "";
      return {
        user: { ...parsed.user, timezone, updatedAt },
        registrationOpen: Boolean(parsed.registrationOpen),
        cloudflareAccessEnabled: Boolean(parsed.cloudflareAccessEnabled),
        forwardAuthEnabled: Boolean(parsed.forwardAuthEnabled),
        uploadsEnabled: Boolean(parsed.uploadsEnabled),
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

function parseIsoMicros(raw: string | undefined): [number, number] | null {
  if (!raw) return null;
  const ms = Date.parse(raw);
  if (Number.isNaN(ms)) return null;
  const fracMatch = /\.(\d+)/.exec(raw);
  const subMsMicros = fracMatch
    ? Number(fracMatch[1].padEnd(6, "0").slice(3, 6))
    : 0;
  return [ms, subMsMicros];
}

function isNewerOrEqualProfile(incoming: User, current: User): boolean {
  const inc = parseIsoMicros(incoming.updatedAt);
  const cur = parseIsoMicros(current.updatedAt);
  if (!inc || !cur) return true;
  if (inc[0] !== cur[0]) return inc[0] > cur[0];
  return inc[1] >= cur[1];
}

export interface AuthStore {
  ready: Accessor<boolean>;
  verified: Accessor<boolean>;
  user: Accessor<User | null>;
  registrationOpen: Accessor<boolean>;
  cloudflareAccessEnabled: Accessor<boolean>;
  forwardAuthEnabled: Accessor<boolean>;
  uploadsEnabled: Accessor<boolean>;
  cfAccessExpired: Accessor<boolean>;
  updatingProfile: Accessor<boolean>;
  loggingOut: Accessor<boolean>;
  sessionEpoch: () => number;
  markCfAccessExpired: () => void;
  markUnauthorized: () => void;
  revalidate: () => Promise<void>;
  updateProfile: (
    input: UpdateMeRequest,
  ) => Promise<{ user?: User; error?: string }>;
  login: (input: LoginRequest) => Promise<{ error?: string }>;
  register: (input: RegisterRequest) => Promise<{ error?: string }>;
  logout: () => Promise<{ error?: string }>;
}

export interface ManagedAuthStore extends AuthStore {
  start: () => () => void;
}

export interface CreateAuthStoreOptions {
  mutationTimeoutMs?: number;
}

export function createAuthStore(
  options: CreateAuthStoreOptions = {},
): ManagedAuthStore {
  const mutationTimeoutMs =
    options.mutationTimeoutMs ?? AUTH_MUTATION_TIMEOUT_MS;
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
  const [uploadsEnabled, setUploadsEnabledSignal] = createSignal(
    initialSnapshot?.uploadsEnabled ?? false,
  );
  const [cfAccessExpired, setCfAccessExpired] = createSignal(false);
  const [updatingProfile, setUpdatingProfile] = createSignal(false);
  const [loggingOut, setLoggingOut] = createSignal(false);

  // Plain JS mirrors keep async logic free of reactive tracking in effects.
  let currentUser: User | null = initialSnapshot?.user ?? null;
  let lastAuthenticatedUserId: string | null = initialSnapshot?.user?.id ?? null;
  let currentRegistrationOpen = initialSnapshot?.registrationOpen ?? false;
  let currentCloudflareAccessEnabled =
    initialSnapshot?.cloudflareAccessEnabled ?? false;
  let currentForwardAuthEnabled = initialSnapshot?.forwardAuthEnabled ?? false;
  let currentUploadsEnabled = initialSnapshot?.uploadsEnabled ?? false;
  let authGeneration = 0;
  let sessionEpoch = 0;
  let authSessionId = 0;
  let verifiedSeq = 0;
  let activeProfileMutationEpoch: number | null = null;
  let logoutInFlight: Promise<{ error?: string }> | null = null;
  let confirmedLogoutUserId: string | null = null;
  let pushCleanupPending = initialSnapshot !== null;
  let authChannel: BroadcastChannel | null = null;

  function advanceSessionEpoch() {
    sessionEpoch += 1;
    activeProfileMutationEpoch = null;
    setUpdatingProfile(false);
  }

  function persistIfSignedIn() {
    if (!currentUser) return;
    writeAuthSnapshot({
      user: currentUser,
      registrationOpen: currentRegistrationOpen,
      cloudflareAccessEnabled: currentCloudflareAccessEnabled,
      forwardAuthEnabled: currentForwardAuthEnabled,
      uploadsEnabled: currentUploadsEnabled,
    });
  }

  function applyUser(next: User | null, isServerVerified = false) {
    const prevId = currentUser?.id ?? null;
    if (next) {
      if (lastAuthenticatedUserId !== next.id) {
        authSessionId += 1;
      }
      lastAuthenticatedUserId = next.id;
    }
    if (prevId && next && prevId !== next.id) {
      advanceSessionEpoch();
      // User switched on a shared device: drop previous read cache only so
      // any unsynced outbox items in the previous user's DB are not destroyed.
      void clearUserReadCache(prevId);
    }
    if (next && isServerVerified && (prevId !== next.id || pushCleanupPending)) {
      // Tear down any surviving browser push subscription that does not belong
      // to the newly active user, retrying on future revalidations if lookup failed.
      const targetUserId = next.id;
      pushCleanupPending = false;
      void cleanupForeignDevicePushSubscription({
        isStale: () => currentUser?.id !== targetUserId || logoutInFlight !== null,
      }).then((res) => {
        if (res === "failed" && currentUser?.id === targetUserId) {
          pushCleanupPending = true;
        }
      });
    }
    currentUser = next;
    setUserSignal(next);
    const nextVerified = Boolean(next && isServerVerified);
    setVerified(nextVerified);
    if (nextVerified) {
      verifiedSeq += 1;
    }
    if (next) {
      setCfAccessExpired(false);
      persistIfSignedIn();
      requestPersistentStorage();
    }
  }

  function applyAppFlags(
    regOpen: boolean,
    cfEnabled: boolean,
    faEnabled: boolean,
    upEnabled: boolean,
  ) {
    currentRegistrationOpen = regOpen;
    currentCloudflareAccessEnabled = cfEnabled;
    currentForwardAuthEnabled = faEnabled;
    currentUploadsEnabled = upEnabled;
    setRegistrationOpenSignal(regOpen);
    setCloudflareAccessEnabledSignal(cfEnabled);
    setForwardAuthEnabledSignal(faEnabled);
    setUploadsEnabledSignal(upEnabled);
    persistIfSignedIn();
  }

  function broadcastAuthEvent(
    type: "logout" | "unauthorized",
    userId: string | null,
  ) {
    try {
      authChannel?.postMessage({ type, userId });
    } catch {
      // BroadcastChannel is best-effort.
    }
  }

  function broadcastUserProfile(next: User) {
    try {
      authChannel?.postMessage({ type: "user", user: next });
    } catch {
      // BroadcastChannel is best-effort.
    }
  }

  function handleUnauthorized(fromBroadcast = false) {
    authGeneration += 1;
    advanceSessionEpoch();
    const startedSessionId = authSessionId;
    const prevId = currentUser?.id ?? null;
    const snapshotUserId = readAuthSnapshot()?.user.id ?? null;
    if (prevId !== null && snapshotUserId === prevId) {
      clearAuthSnapshot();
    }
    if (prevId) {
      // Keep the per-user outbox intact on 401 so an expired 30-day session
      // never silently destroys unsynced writes.
      void clearUserReadCache(prevId);
    }
    if (!fromBroadcast) {
      void invalidateDevicePushSubscription({
        isStale: () => {
          if (authSessionId !== startedSessionId) return true;
          const snapshotId = readAuthSnapshot()?.user.id ?? null;
          return prevId !== null && snapshotId !== null && snapshotId !== prevId;
        },
      });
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
    const startedVerifiedSeq = verifiedSeq;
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
        if (verifiedSeq === startedVerifiedSeq) {
          setVerified(false);
          setCfAccessExpired(true);
        }
      } else if (appRes.value.data) {
        applyAppFlags(
          appRes.value.data.registrationOpen,
          appRes.value.data.cloudflareAccessEnabled,
          Boolean(appRes.value.data.forwardAuthEnabled),
          Boolean(appRes.value.data.uploadsEnabled),
        );
      }
    }

    if (meRes.status === "fulfilled") {
      const { data, response } = meRes.value;
      if (isCloudflareAccessRedirect(response)) {
        if (verifiedSeq === startedVerifiedSeq) {
          setVerified(false);
          setCfAccessExpired(true);
        }
      } else if (data) {
        if (confirmedLogoutUserId !== null && data.id === confirmedLogoutUserId) {
          // Confirmed logout teardown is still running (for example before an
          // edge-auth SSO logoutUrl redirect); do not re-apply the signing-out
          // user or increment authSessionId and abort teardown.
        } else {
          const effective =
            currentUser &&
            currentUser.id === data.id &&
            !isNewerOrEqualProfile(data, currentUser)
              ? currentUser
              : data;
          applyUser(effective, true);
        }
      } else if (response?.status === 401) {
        if (
          verifiedSeq === startedVerifiedSeq &&
          (confirmedLogoutUserId === null || currentUser !== null)
        ) {
          handleUnauthorized(false);
        }
      }
      // On 5xx/408/425/429 keep any hydrated cached user intact.
    }
    // On network rejection (TypeError) keep any hydrated cached user intact.

    setReady(true);
  }

  function start(): () => void {
    if (typeof BroadcastChannel !== "undefined") {
      try {
        authChannel = new BroadcastChannel(AUTH_CHANNEL_NAME);
        authChannel.onmessage = (event: MessageEvent) => {
          const msg = event.data as
            | { type?: string; userId?: string | null; user?: User }
            | undefined;
          if (msg?.type === "logout" || msg?.type === "unauthorized") {
            if (currentUser && msg.userId === currentUser.id) {
              handleUnauthorized(true);
            } else if (msg.type === "logout" && currentUser) {
              void refreshBootstrap();
            }
          } else if (
            msg?.type === "user" &&
            msg.user &&
            currentUser &&
            msg.user.id === currentUser.id &&
            isNewerOrEqualProfile(msg.user, currentUser)
          ) {
            // Sync newer profile updates from sibling tabs without altering
            // verification, CF-expiry, or in-flight bootstrap session checks.
            currentUser = msg.user;
            setUserSignal(msg.user);
            persistIfSignedIn();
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
  }

  async function updateProfile(
    input: UpdateMeRequest,
  ): Promise<{ user?: User; error?: string }> {
    const startedUserId = currentUser?.id ?? null;
    if (!startedUserId) {
      return { error: "Not signed in." };
    }
    const startedEpoch = sessionEpoch;
    if (activeProfileMutationEpoch === startedEpoch) {
      return { error: "A profile update is already in progress." };
    }

    activeProfileMutationEpoch = startedEpoch;
    setUpdatingProfile(true);
    try {
      const { data, error, response } = await api.PATCH("/api/auth/me", {
        body: input,
        headers: { "X-Expected-User-Id": startedUserId },
      });
      if (sessionEpoch !== startedEpoch || currentUser?.id !== startedUserId) {
        return { error: "Session changed." };
      }
      if (isCloudflareAccessRedirect(response)) {
        markCfAccessExpired();
        return { error: "Session expired. Reload to sign in." };
      }
      if (response?.status === 401) {
        handleUnauthorized(false);
        return { error: error?.error ?? "Session expired. Sign in again." };
      }
      if (response?.headers.get("x-user-mismatch") === "1") {
        void refreshBootstrap();
        return { error: error?.error ?? "Session changed. Reloading account." };
      }
      if (error || !data) {
        if (response?.status === 409) {
          void refreshBootstrap();
        }
        return { error: error?.error ?? "Could not update profile." };
      }
      if (data.id !== startedUserId) {
        void refreshBootstrap();
        return { error: "Session changed." };
      }
      if (!currentUser || isNewerOrEqualProfile(data, currentUser)) {
        applyUser(data, true);
        broadcastUserProfile(data);
      } else {
        verifiedSeq += 1;
        setVerified(true);
        setCfAccessExpired(false);
      }
      // Always return this PATCH's own receipt so compensating Undo checks its
      // exact updatedAt and fails with 409 rather than overwriting a newer edit.
      return { user: data };
    } catch {
      return { error: "Could not reach the server to save your changes." };
    } finally {
      if (activeProfileMutationEpoch === startedEpoch) {
        activeProfileMutationEpoch = null;
        setUpdatingProfile(false);
      }
    }
  }

  async function login(input: LoginRequest): Promise<{ error?: string }> {
    return withAuthLock(async () => {
      try {
        const { data, error, response } = await runWithAbortTimeout(
          (signal) => api.POST("/api/auth/login", { body: input, signal }),
          mutationTimeoutMs,
        );
        if (isCloudflareAccessRedirect(response)) {
          setCfAccessExpired(true);
          return { error: "Session expired. Reload to sign in." };
        }
        if (error || !data) {
          return { error: error?.error ?? "Unable to sign in." };
        }
        authGeneration += 1;
        authSessionId += 1;
        advanceSessionEpoch();
        applyUser(data, true);
        return {};
      } catch {
        // Reconcile asynchronously in case the server committed before abort.
        void refreshBootstrap();
        return { error: "Could not reach the server to sign in." };
      }
    });
  }

  async function register(input: RegisterRequest): Promise<{ error?: string }> {
    const createdResult = await withAuthLock(
      async (): Promise<{ created?: User; error?: string }> => {
        try {
          const { data, error, response } = await runWithAbortTimeout(
            (signal) => api.POST("/api/auth/register", { body: input, signal }),
            mutationTimeoutMs,
          );
          if (isCloudflareAccessRedirect(response)) {
            setCfAccessExpired(true);
            return { error: "Session expired. Reload to sign in." };
          }
          if (error || !data) {
            return { error: error?.error ?? "Unable to create account." };
          }
          authGeneration += 1;
          authSessionId += 1;
          advanceSessionEpoch();
          applyUser(data, true);
          return { created: data };
        } catch {
          void refreshBootstrap();
          return { error: "Could not reach the server to create your account." };
        }
      },
    );
    if (createdResult.error || !createdResult.created) {
      return { error: createdResult.error ?? "Unable to create account." };
    }
    try {
      const appRes = await api.GET("/api/app");
      if (appRes.data) {
        applyAppFlags(
          appRes.data.registrationOpen,
          appRes.data.cloudflareAccessEnabled,
          Boolean(appRes.data.forwardAuthEnabled),
          Boolean(appRes.data.uploadsEnabled),
        );
      }
    } catch {
      // Optional post-register bootstrap refresh; keep the signed-in session active.
    }
    return {};
  }

  async function performLogout(): Promise<{ error?: string }> {
    let postLogoutEpoch: number | null = null;
    const signingOutUserId = currentUser?.id ?? lastAuthenticatedUserId;
    const startedAuthSessionId = authSessionId;
    try {
      const result = await withAuthLock(async (): Promise<{
        error?: string;
        redirected?: boolean;
        aborted?: boolean;
      }> => {
        if (authSessionId !== startedAuthSessionId) {
          return { aborted: true };
        }
        const capturedPush = await captureDeviceSubscription();
        if (authSessionId !== startedAuthSessionId) {
          return { aborted: true };
        }
        const pushEndpoint =
          capturedPush.status === "found"
            ? capturedPush.subscription.endpoint
            : undefined;
        let logoutUrl: string | null | undefined;
        let logoutConfirmed = false;
        for (let attempt = 0; attempt < 2; attempt += 1) {
          if (authSessionId !== startedAuthSessionId) {
            return { aborted: true };
          }
          try {
            const { data, error, response } = await runWithAbortTimeout(
              (signal) =>
                api.POST("/api/auth/logout", {
                  signal,
                  ...(pushEndpoint ? { body: { pushEndpoint } } : {}),
                  ...(signingOutUserId
                    ? { headers: { "X-Expected-User-Id": signingOutUserId } }
                    : {}),
                }),
              mutationTimeoutMs,
            );
            if (response?.headers.get("x-user-mismatch") === "1") {
              void refreshBootstrap();
              return {
                error: error?.error ?? "Session changed. Reloading account.",
              };
            }
            if (error || !response.ok) {
              return { error: error?.error ?? "Unable to sign out." };
            }
            logoutUrl = data?.logoutUrl;
            logoutConfirmed = true;
            break;
          } catch {
            // POST /api/auth/logout is idempotent; retry once on transport
            // drop so a committed server logout still completes local offline
            // DB deletion and SSO redirect rather than falling into 401.
            if (attempt === 0) {
              continue;
            }
            void refreshBootstrap();
            return { error: "Could not reach the server to sign out." };
          }
        }
        const isLogoutStale = () => {
          if (authSessionId !== startedAuthSessionId) return true;
          const snapshotId = readAuthSnapshot()?.user.id ?? null;
          return snapshotId !== null && snapshotId !== signingOutUserId;
        };
        if (!logoutConfirmed || isLogoutStale()) {
          return { aborted: true };
        }
        // Invalidate in-flight bootstrap/profile responses and clear the local
        // auth state + snapshot immediately on confirmed logout so closing the
        // tab or receiving a bootstrap response during async teardown cannot
        // leave stale auth state behind.
        authGeneration += 1;
        advanceSessionEpoch();
        postLogoutEpoch = sessionEpoch;
        confirmedLogoutUserId = signingOutUserId;
        clearAuthSnapshot();
        currentUser = null;
        lastAuthenticatedUserId = null;
        setUserSignal(null);
        setVerified(false);
        setCfAccessExpired(false);
        if (signingOutUserId) {
          await deleteUserOfflineDatabase(signingOutUserId);
        }
        if (isLogoutStale()) {
          return { aborted: true };
        }
        // Bounded, non-throwing local teardown runs before SSO redirect navigation
        // and re-checks the live browser subscription even when a pre-logout
        // snapshot was captured so concurrent E1->E2 rotations are also torn down.
        if (capturedPush.status === "found") {
          await invalidateDevicePushSubscription(
            { isStale: isLogoutStale },
            capturedPush.subscription,
          );
        } else {
          await invalidateDevicePushSubscription({ isStale: isLogoutStale });
        }
        if (isLogoutStale()) {
          return { aborted: true };
        }
        broadcastAuthEvent("logout", signingOutUserId);
        if (logoutUrl) {
          if (logoutUrl === "/oauth2/sign_out") {
            // Pause on the proxy sign-in button page after clearing the shared cookie,
            // preserving the current app origin so signing back in returns here rather
            // than landing on auth.example.com/.
            const origin = window.location.origin;
            const signInTarget = `${origin}/oauth2/sign_in?rd=${encodeURIComponent(`${origin}/`)}`;
            window.location.assign(`${logoutUrl}?rd=${encodeURIComponent(signInTarget)}`);
          } else {
            window.location.assign(logoutUrl);
          }
          return { redirected: true };
        }
        return {};
      });
      if (result.error) {
        return { error: result.error };
      }
      if (result.redirected || result.aborted) {
        return {};
      }
    } finally {
      if (confirmedLogoutUserId !== null && currentUser === null) {
        // Discard any bootstrap refresh started during confirmed-logout
        // teardown so a late same-user response cannot apply after this marker
        // clears.
        authGeneration += 1;
      }
      confirmedLogoutUserId = null;
      logoutInFlight = null;
      setLoggingOut(false);
    }
    try {
      const appRes = await api.GET("/api/app");
      if (appRes.data && sessionEpoch === postLogoutEpoch) {
        applyAppFlags(
          appRes.data.registrationOpen,
          appRes.data.cloudflareAccessEnabled,
          Boolean(appRes.data.forwardAuthEnabled),
          Boolean(appRes.data.uploadsEnabled),
        );
      }
    } catch {
      // Optional post-logout bootstrap refresh.
    }
    return {};
  }

  function logout(): Promise<{ error?: string }> {
    if (logoutInFlight) return logoutInFlight;
    setLoggingOut(true);
    logoutInFlight = performLogout();
    return logoutInFlight;
  }

  return {
    ready,
    verified,
    user,
    registrationOpen,
    cloudflareAccessEnabled,
    forwardAuthEnabled,
    uploadsEnabled,
    cfAccessExpired,
    updatingProfile,
    loggingOut,
    sessionEpoch: () => sessionEpoch,
    markCfAccessExpired,
    markUnauthorized,
    revalidate: refreshBootstrap,
    updateProfile,
    login,
    register,
    logout,
    start,
  };
}

export function setAuthContext(store: AuthStore): void {
  setContext(AUTH_CONTEXT_KEY, store);
}

export function useAuth(): AuthStore {
  const store = getContext<AuthStore | undefined>(AUTH_CONTEXT_KEY);
  if (!store) {
    throw new Error("useAuth must be used inside <AuthProvider>");
  }
  return store;
}
