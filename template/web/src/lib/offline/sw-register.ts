import { notifySwUpdateReady } from "./store.svelte";

export function registerServiceWorker(options?: {
  force?: boolean;
  onReload?: () => void;
}): void {
  if (
    (!import.meta.env.PROD && !options?.force) ||
    typeof window === "undefined" ||
    typeof navigator === "undefined" ||
    !("serviceWorker" in navigator)
  ) {
    return;
  }

  let userRequestedReload = false;
  let reloading = false;
  const triggerReload = options?.onReload ?? (() => window.location.reload());

  const announceWaiting = (worker: ServiceWorker | null | undefined) => {
    if (!worker || !navigator.serviceWorker.controller) return;
    notifySwUpdateReady(() => {
      userRequestedReload = true;
      if (worker.state === "activated") {
        if (!reloading) {
          reloading = true;
          triggerReload();
        }
        return;
      }
      worker.postMessage({ type: "SKIP_WAITING" });
    });
  };

  navigator.serviceWorker.addEventListener("controllerchange", () => {
    if (userRequestedReload && !reloading) {
      reloading = true;
      triggerReload();
    }
  });

  const doRegister = () => {
    navigator.serviceWorker
      .register("/sw.js", { updateViaCache: "none" })
      .then((registration) => {
        let observedInstalling: ServiceWorker | null = null;
        const watchInstalling = (installing: ServiceWorker | null | undefined) => {
          if (!installing || installing === observedInstalling) return;
          observedInstalling = installing;
          if (installing.state === "installed") {
            announceWaiting(registration.waiting ?? installing);
            return;
          }
          installing.addEventListener("statechange", () => {
            if (installing.state === "installed") {
              announceWaiting(registration.waiting ?? installing);
            }
          });
        };

        if (registration.waiting) {
          announceWaiting(registration.waiting);
        }
        watchInstalling(registration.installing);

        registration.addEventListener("updatefound", () => {
          watchInstalling(registration.installing);
        });

        const checkUpdate = () => {
          void registration.update().catch(() => {});
        };
        window.addEventListener("online", checkUpdate);
        document.addEventListener("visibilitychange", () => {
          if (document.visibilityState === "visible") {
            checkUpdate();
          }
        });
      })
      .catch(() => {
        // Service worker registration is best-effort (e.g. plain-HTTP LAN or private mode).
      });
  };

  if (document.readyState === "complete") {
    doRegister();
  } else {
    window.addEventListener("load", doRegister, { once: true });
  }
}
