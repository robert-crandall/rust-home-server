<script lang="ts">
  import { useAuth } from "../lib/auth.svelte";
  import {
    confirmDiscardInMemoryOutbox,
    useOffline,
  } from "../lib/offline/store.svelte";

  const auth = useAuth();
  const offline = useOffline();

  const attentionItems = $derived(
    offline.items().filter((i) => i.status === "conflict" || i.status === "failed"),
  );

  const needsReauth = $derived(
    auth.cfAccessExpired() || offline.authPaused() === "cf_access",
  );

  const visible = $derived(
    needsReauth ||
      !offline.online() ||
      offline.attentionCount() > 0 ||
      offline.pendingCount() > 0 ||
      offline.showSyncing() ||
      offline.degradedStorage() ||
      offline.swUpdateReady(),
  );

  const summaryText = $derived.by(() => {
    const pending = offline.pendingCount();
    const attention = offline.attentionCount();
    const degraded = offline.degradedStorage();
    if (needsReauth) {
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
  });

  const alertTone = $derived(
    needsReauth || offline.attentionCount() > 0 || offline.degradedStorage()
      ? "alert-warning"
      : "alert-info",
  );
</script>

{#if visible}
  <section aria-label="Sync status" class="flex flex-col gap-2">
    <div
      class={[
        "alert alert-soft text-sm flex flex-wrap items-center justify-between gap-3 py-2.5",
        alertTone,
      ]}
    >
      <span role="status" aria-live="polite" aria-atomic="true">
        {summaryText}
        {#if offline.degradedStorage() && (needsReauth || offline.attentionCount() > 0 || offline.pendingCount() > 0)}
          {" "}
          (Temporary memory only - closing this tab will lose unsynced changes.)
        {/if}
      </span>

      <div class="flex flex-wrap items-center gap-2">
        {#if needsReauth}
          <a
            href="/api/auth/reauth"
            class="btn btn-primary btn-xs"
            onclick={(e) => {
              if (!confirmDiscardInMemoryOutbox("Signing in again")) {
                e.preventDefault();
              }
            }}
          >
            Sign in again
          </a>
        {/if}

        {#if !needsReauth && offline.online() && offline.pendingCount() > 0 && !offline.syncing()}
          <button
            type="button"
            class="btn btn-outline btn-xs"
            onclick={() => void offline.flush()}
          >
            Sync now
          </button>
        {/if}

        {#if offline.swUpdateReady()}
          <button
            type="button"
            class="btn btn-primary btn-xs"
            onclick={() => offline.applySwUpdate()}
          >
            Reload
          </button>
        {/if}
      </div>
    </div>

    {#if attentionItems.length > 0}
      <details class="collapse collapse-arrow border border-base-300 bg-base-100 rounded-box">
        <summary class="collapse-title text-sm font-medium py-2.5 min-h-0">
          Review {attentionItems.length} {attentionItems.length === 1 ? "unsynced change" : "unsynced changes"}
        </summary>
        <div class="collapse-content flex flex-col gap-2 pt-0">
          {#each attentionItems as item (item.id)}
            <div
              class="flex flex-wrap items-center justify-between gap-2 border-t border-base-200 pt-2 text-sm"
            >
              <div class="flex flex-col gap-0.5 min-w-0">
                <span class="font-medium text-base-content">{item.label}</span>
                <span class="text-xs text-muted">
                  {item.status === "conflict" ? "Conflict: " : ""}
                  {item.error ?? "Could not sync this change."}
                </span>
              </div>
              <div class="flex items-center gap-2 shrink-0">
                {#if !item.indeterminate}
                  <button
                    type="button"
                    class="btn btn-outline btn-xs"
                    onclick={() => void offline.retryItem(item.id)}
                  >
                    Retry
                  </button>
                {/if}
                <button
                  type="button"
                  class="btn btn-ghost btn-xs text-error"
                  onclick={() => void offline.discardItem(item.id)}
                >
                  Discard
                </button>
              </div>
            </div>
          {/each}
        </div>
      </details>
    {/if}
  </section>
{/if}
