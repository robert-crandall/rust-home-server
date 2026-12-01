import { notifySwUpdateReady } from "./store";

export function registerServiceWorker(): void {
  if (
    !import.meta.env.PROD ||
    typeof window === "undefined" ||
    typeof navigator === "undefined" ||
    !("serviceWorker" in navigator)
  ) {
    return;
  }

  let userRequestedReload = false;
  let reloading = false;

  const announceWaiting = (worker: ServiceWorker | null | undefined) => {
    if (!worker || !navigator.serviceWorker.controller) return;
    notifySwUpdateReady(() => {
      userRequestedReload = true;
      worker.postMessage({ type: "SKIP_WAITING" });
    });
  };

  navigator.serviceWorker.addEventListener("controllerchange", () => {
    if (userRequestedReload && !reloading) {
      reloading = true;
      window.location.reload();
    }
  });

  window.addEventListener("load", () => {
    navigator.serviceWorker
      .register("/sw.js", { updateViaCache: "none" })
      .then((registration) => {
        if (registration.waiting) {
          announceWaiting(registration.waiting);
        }

        registration.addEventListener("updatefound", () => {
          const installing = registration.installing;
          if (!installing) return;
          installing.addEventListener("statechange", () => {
            if (installing.state === "installed") {
              announceWaiting(registration.waiting ?? installing);
            }
          });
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
  });
}
