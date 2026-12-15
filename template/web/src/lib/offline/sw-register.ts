import { getMemoryOutboxCount } from "./storage";
import { hasSwAutoReloadVeto, notifySwUpdateReady } from "./store.svelte";

const AUTO_RELOAD_COOLDOWN_KEY = "home-app:sw-auto-reload";
const DEFAULT_RESUME_THRESHOLD_MS = 5 * 60 * 1000;
const DEFAULT_COOLDOWN_MS = 30 * 1000;

const NON_EDITING_INPUT_TYPES = new Set([
  "button",
  "checkbox",
  "file",
  "hidden",
  "image",
  "radio",
  "reset",
  "submit",
]);

export interface RegisterServiceWorkerOptions {
  force?: boolean;
  onReload?: () => void;
  now?: () => number;
}

type AttachFn = (
  registration: ServiceWorkerRegistration,
  meta: { boot: boolean },
) => void;

let attachRegistration: AttachFn | null = null;
const trackedRegistrations = new WeakSet<ServiceWorkerRegistration>();

function canRegisterServiceWorker(force?: boolean): boolean {
  return (
    (import.meta.env.PROD || Boolean(force)) &&
    typeof window !== "undefined" &&
    typeof navigator !== "undefined" &&
    "serviceWorker" in navigator &&
    typeof navigator.serviceWorker.register === "function"
  );
}

function isEditingOrModalOpen(): boolean {
  if (typeof document === "undefined") return false;
  const active = document.activeElement;
  if (active instanceof HTMLElement) {
    if (
      active instanceof HTMLTextAreaElement ||
      active instanceof HTMLSelectElement ||
      active.isContentEditable
    ) {
      return true;
    }
    if (active instanceof HTMLInputElement) {
      const inputType = (active.type || "text").toLowerCase();
      if (!NON_EDITING_INPUT_TYPES.has(inputType)) {
        return true;
      }
    }
  }
  return Boolean(
    document.querySelector('dialog[open], [role="dialog"][aria-modal="true"]'),
  );
}

function isOutsideAutoReloadCooldown(nowMs: number, cooldownMs: number): boolean {
  try {
    const raw = window.sessionStorage.getItem(AUTO_RELOAD_COOLDOWN_KEY);
    if (!raw) return true;
    const last = Number(raw);
    if (!Number.isFinite(last)) return true;
    return nowMs - last < 0 || nowMs - last >= cooldownMs;
  } catch {
    // Fail closed when sessionStorage is unavailable so we can never reload-loop.
    return false;
  }
}

function recordAutoReloadCooldown(nowMs: number): boolean {
  try {
    window.sessionStorage.setItem(AUTO_RELOAD_COOLDOWN_KEY, String(nowMs));
    return true;
  } catch {
    return false;
  }
}

async function registerAppServiceWorkerInternal(options?: {
  force?: boolean;
  boot?: boolean;
}): Promise<ServiceWorkerRegistration | undefined> {
  if (!canRegisterServiceWorker(options?.force)) {
    return undefined;
  }
  const registration = await navigator.serviceWorker.register("/sw.js", {
    updateViaCache: "none",
  });
  attachRegistration?.(registration, { boot: Boolean(options?.boot) });
  return registration;
}

/**
 * Register `/sw.js` and attach update tracking once per registration. Safe to
 * invoke from both boot-time `registerServiceWorker()` and push-setup recovery
 * after a failed initial install.
 */
export async function registerAppServiceWorker(options?: {
  force?: boolean;
}): Promise<ServiceWorkerRegistration | undefined> {
  return registerAppServiceWorkerInternal({
    force: options?.force,
    boot: false,
  });
}

export function registerServiceWorker(
  options?: RegisterServiceWorkerOptions,
): () => void {
  if (!canRegisterServiceWorker(options?.force)) {
    return () => {};
  }

  const now = options?.now ?? (() => Date.now());
  const triggerReload = options?.onReload ?? (() => window.location.reload());
  let baselineController = navigator.serviceWorker.controller;

  let disposed = false;
  let reloadMode: "none" | "manual" | "auto" = "none";
  let requestedWorker: ServiceWorker | null = null;
  let reloading = false;
  let controllerReplaced = false;
  let waitingWorker: ServiceWorker | null = null;
  let activeRegistration: ServiceWorkerRegistration | null = null;
  let hiddenAt: number | null =
    document.visibilityState === "hidden" ? now() : null;
  const cleanups: Array<() => void> = [];

  const isSafeToAutoReload = (): boolean => {
    if (getMemoryOutboxCount() > 0) return false;
    if (hasSwAutoReloadVeto()) return false;
    if (isEditingOrModalOpen()) return false;
    return isOutsideAutoReloadCooldown(now(), DEFAULT_COOLDOWN_MS);
  };

  const commitReload = (mode: "manual" | "auto") => {
    if (disposed || reloading) return;
    if (mode === "auto") {
      if (!isSafeToAutoReload()) {
        reloadMode = "none";
        requestedWorker = null;
        return;
      }
      if (!recordAutoReloadCooldown(now())) {
        reloadMode = "none";
        requestedWorker = null;
        return;
      }
    }
    reloading = true;
    triggerReload();
  };

  const isLiveWaitingWorker = (
    worker: ServiceWorker | null | undefined,
  ): boolean =>
    Boolean(
      worker &&
        worker.state !== "activated" &&
        worker.state !== "redundant" &&
        worker !== navigator.serviceWorker.controller,
    );

  const applyWorker = (
    worker: ServiceWorker | null,
    mode: "manual" | "auto",
  ) => {
    if (disposed || reloading) return;
    if (mode === "auto" && reloadMode === "manual") return;
    if (mode === "auto" && !isSafeToAutoReload()) return;

    // Always prefer activating a newer waiting worker over reloading into an
    // earlier cross-tab controller replacement.
    if (worker && isLiveWaitingWorker(worker)) {
      reloadMode = mode;
      requestedWorker = worker;
      worker.postMessage({ type: "SKIP_WAITING" });
      return;
    }

    if (
      controllerReplaced ||
      worker?.state === "activated" ||
      (worker && worker === navigator.serviceWorker.controller)
    ) {
      reloadMode = mode;
      requestedWorker = null;
      commitReload(mode);
    }
  };

  const trackWaitingRedundancy = (worker: ServiceWorker) => {
    if (typeof worker.addEventListener !== "function") return;
    const onStateChange = () => {
      if (worker.state !== "redundant") return;
      if (waitingWorker === worker) {
        waitingWorker = null;
      }
      if (requestedWorker === worker) {
        requestedWorker = null;
        reloadMode = "none";
      }
    };
    worker.addEventListener("statechange", onStateChange);
    if (typeof worker.removeEventListener === "function") {
      cleanups.push(() => worker.removeEventListener("statechange", onStateChange));
    }
  };

  const announceWaiting = (
    worker: ServiceWorker | null | undefined,
    isBoot: boolean,
  ) => {
    if (
      disposed ||
      !worker ||
      worker.state === "redundant" ||
      !navigator.serviceWorker.controller
    ) {
      return;
    }
    if (waitingWorker !== worker) {
      waitingWorker = worker;
      trackWaitingRedundancy(worker);
    }
    notifySwUpdateReady(() => {
      applyWorker(waitingWorker, "manual");
    });
    if (isBoot) {
      applyWorker(worker, "auto");
    }
  };

  const onControllerChange = () => {
    if (disposed) return;
    const currentController = navigator.serviceWorker.controller;
    if (!baselineController && currentController) {
      baselineController = currentController;
      return;
    }

    const matchesRequested =
      requestedWorker === null ||
      !currentController ||
      currentController === requestedWorker ||
      currentController === baselineController;

    if (
      baselineController &&
      currentController &&
      currentController !== baselineController
    ) {
      controllerReplaced = true;
      if (waitingWorker === currentController) {
        waitingWorker = null;
      }
    }

    if (reloadMode !== "none" && matchesRequested) {
      commitReload(reloadMode);
      return;
    }

    if (controllerReplaced) {
      notifySwUpdateReady(() => {
        applyWorker(waitingWorker, "manual");
      });
    }
  };

  navigator.serviceWorker.addEventListener("controllerchange", onControllerChange);
  cleanups.push(() => {
    navigator.serviceWorker.removeEventListener(
      "controllerchange",
      onControllerChange,
    );
  });

  const handleResume = () => {
    const awayMs = hiddenAt !== null ? now() - hiddenAt : 0;
    hiddenAt = null;
    void activeRegistration?.update().catch(() => {});
    if (awayMs < DEFAULT_RESUME_THRESHOLD_MS) return;
    const hasReadyUpdate =
      controllerReplaced || isLiveWaitingWorker(waitingWorker);
    if (hasReadyUpdate) {
      applyWorker(waitingWorker, "auto");
    }
  };

  const onVisibilityChange = () => {
    if (disposed) return;
    if (document.visibilityState === "hidden") {
      if (hiddenAt === null) {
        hiddenAt = now();
      }
      return;
    }
    if (document.visibilityState === "visible") {
      handleResume();
    }
  };

  const onPageShow = (event: PageTransitionEvent) => {
    if (disposed || !event.persisted) return;
    handleResume();
  };

  const onOnline = () => {
    if (disposed) return;
    void activeRegistration?.update().catch(() => {});
  };

  document.addEventListener("visibilitychange", onVisibilityChange);
  window.addEventListener("pageshow", onPageShow);
  window.addEventListener("online", onOnline);
  cleanups.push(() => {
    document.removeEventListener("visibilitychange", onVisibilityChange);
    window.removeEventListener("pageshow", onPageShow);
    window.removeEventListener("online", onOnline);
  });

  const attach: AttachFn = (registration, { boot }) => {
    if (disposed || trackedRegistrations.has(registration)) return;
    trackedRegistrations.add(registration);
    activeRegistration = registration;

    let observedInstalling: ServiceWorker | null = null;
    const watchInstalling = (installing: ServiceWorker | null | undefined) => {
      if (!installing || installing === observedInstalling) return;
      observedInstalling = installing;
      if (installing.state === "installed") {
        announceWaiting(registration.waiting ?? installing, false);
        return;
      }
      installing.addEventListener("statechange", () => {
        if (installing.state === "installed") {
          announceWaiting(registration.waiting ?? installing, false);
        }
      });
    };

    if (registration.waiting) {
      announceWaiting(registration.waiting, boot);
    }
    watchInstalling(registration.installing);

    const onUpdateFound = () => {
      watchInstalling(registration.installing);
    };
    registration.addEventListener("updatefound", onUpdateFound);
    cleanups.push(() => {
      registration.removeEventListener("updatefound", onUpdateFound);
      trackedRegistrations.delete(registration);
    });
  };
  attachRegistration = attach;
  cleanups.push(() => {
    if (attachRegistration === attach) {
      attachRegistration = null;
    }
  });

  const doRegister = () => {
    if (disposed) return;
    void registerAppServiceWorkerInternal({
      force: options?.force,
      boot: true,
    }).catch(() => {
      // Service worker registration is best-effort (e.g. plain-HTTP LAN or private mode).
    });
  };

  if (document.readyState === "complete") {
    doRegister();
  } else {
    window.addEventListener("load", doRegister, { once: true });
    cleanups.push(() => window.removeEventListener("load", doRegister));
  }

  return () => {
    disposed = true;
    for (const cleanup of cleanups) cleanup();
  };
}
