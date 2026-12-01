import { For, Show } from "solid-js";
import { useAuth } from "../lib/auth";
import { confirmDiscardInMemoryOutbox, useOffline } from "../lib/offline/store";

export function OfflineStatusBar() {
  const auth = useAuth();
  const offline = useOffline();

  const attentionItems = () =>
    offline.items().filter((i) => i.status === "conflict" || i.status === "failed");

  const needsReauth = () =>
    auth.cfAccessExpired() || offline.authPaused() === "cf_access";

  const visible = () =>
    needsReauth() ||
    !offline.online() ||
    offline.attentionCount() > 0 ||
    offline.pendingCount() > 0 ||
    offline.showSyncing() ||
    offline.degradedStorage() ||
    offline.swUpdateReady();

  const summaryText = () => {
    const pending = offline.pendingCount();
    const attention = offline.attentionCount();
    const degraded = offline.degradedStorage();
    if (needsReauth()) {
      return pending > 0
        ? `Session expired - sign in again to sync ${pending} ${degraded ? "unsaved in-memory" : "saved"} ${pending === 1 ? "change" : "changes"}.`
        : "Session expired - sign in again to reconnect.";
    }
    if (attention > 0) {
      return `${attention} ${attention === 1 ? "change needs" : "changes need"} attention.`;
    }
    if (!offline.online()) {
      if (pending > 0) {
        return degraded
          ? `Offline - ${pending} ${pending === 1 ? "change" : "changes"} held in temporary memory (keep this tab open).`
          : `Offline - ${pending} ${pending === 1 ? "change" : "changes"} saved on this device.`;
      }
      return "Offline - viewing cached data.";
    }
    if (offline.showSyncing()) {
      return pending > 0
        ? `Syncing ${pending} ${pending === 1 ? "change" : "changes"}...`
        : "Syncing...";
    }
    if (pending > 0) {
      return `${pending} ${pending === 1 ? "change" : "changes"} waiting to sync.`;
    }
    if (offline.swUpdateReady()) {
      return "A newer version of the app is ready.";
    }
    return "Offline storage is unavailable - changes stay in memory only while this tab is open.";
  };

  const alertTone = () => {
    if (needsReauth() || offline.attentionCount() > 0 || offline.degradedStorage()) {
      return "alert-warning";
    }
    return "alert-info";
  };

  return (
    <Show when={visible()}>
      <section aria-label="Sync status" class="flex flex-col gap-2">
        <div
          class={[
            "alert alert-soft text-sm flex flex-wrap items-center justify-between gap-3 py-2.5",
            alertTone(),
          ]}
        >
          <span role="status" aria-live="polite" aria-atomic="true">
            {summaryText()}
            <Show
              when={
                offline.degradedStorage() &&
                (needsReauth() || offline.attentionCount() > 0 || offline.pendingCount() > 0)
              }
            >
              {" "}
              (Temporary memory only - closing this tab will lose unsynced changes.)
            </Show>
          </span>

          <div class="flex flex-wrap items-center gap-2">
            <Show when={needsReauth()}>
              <a
                href="/api/auth/reauth"
                class="btn btn-primary btn-xs"
                onClick={(e) => {
                  if (!confirmDiscardInMemoryOutbox("Signing in again")) {
                    e.preventDefault();
                  }
                }}
              >
                Sign in again
              </a>
            </Show>

            <Show
              when={
                !needsReauth() &&
                offline.online() &&
                offline.pendingCount() > 0 &&
                !offline.syncing()
              }
            >
              <button
                type="button"
                class="btn btn-outline btn-xs"
                onClick={() => void offline.flush()}
              >
                Sync now
              </button>
            </Show>

            <Show when={offline.swUpdateReady()}>
              <button
                type="button"
                class="btn btn-primary btn-xs"
                onClick={() => offline.applySwUpdate()}
              >
                Reload
              </button>
            </Show>
          </div>
        </div>

        <Show when={attentionItems().length > 0}>
          <details class="collapse collapse-arrow border border-base-300 bg-base-100 rounded-box">
            <summary class="collapse-title text-sm font-medium py-2.5 min-h-0">
              Review {attentionItems().length}{" "}
              {attentionItems().length === 1 ? "unsynced change" : "unsynced changes"}
            </summary>
            <div class="collapse-content flex flex-col gap-2 pt-0">
              <For each={attentionItems()}>
                {(item) => (
                  <div class="flex flex-wrap items-center justify-between gap-2 border-t border-base-200 pt-2 text-sm">
                    <div class="flex flex-col gap-0.5 min-w-0">
                      <span class="font-medium text-base-content">{item.label}</span>
                      <span class="text-xs text-muted">
                        {item.status === "conflict" ? "Conflict: " : ""}
                        {item.error ?? "Could not sync this change."}
                      </span>
                    </div>
                    <div class="flex items-center gap-2 shrink-0">
                      <Show when={!item.indeterminate}>
                        <button
                          type="button"
                          class="btn btn-outline btn-xs"
                          onClick={() => void offline.retryItem(item.id)}
                        >
                          Retry
                        </button>
                      </Show>
                      <button
                        type="button"
                        class="btn btn-ghost btn-xs text-error"
                        onClick={() => void offline.discardItem(item.id)}
                      >
                        Discard
                      </button>
                    </div>
                  </div>
                )}
              </For>
            </div>
          </details>
        </Show>
      </section>
    </Show>
  );
}
