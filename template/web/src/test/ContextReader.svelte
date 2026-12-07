<script lang="ts">
  import { untrack } from "svelte";
  import { useAuth, type AuthStore } from "../lib/auth.svelte";
  import { useOffline, type OfflineStore } from "../lib/offline/store.svelte";
  import { useToast, type ToastStore } from "../lib/toast.svelte";

  let {
    kind,
    onAuth,
    onOffline,
    onToast,
  }: {
    kind: "auth" | "offline" | "toast";
    onAuth?: (store: AuthStore) => void;
    onOffline?: (store: OfflineStore) => void;
    onToast?: (store: ToastStore) => void;
  } = $props();

  const auth = untrack(() => (kind === "auth" ? useAuth() : null));
  const offline = untrack(() => (kind === "offline" ? useOffline() : null));
  const toast = untrack(() => (kind === "toast" ? useToast() : null));

  untrack(() => {
    if (auth) onAuth?.(auth);
    if (offline) onOffline?.(offline);
    if (toast) onToast?.(toast);
  });
</script>

{#if auth}
  <span data-uploads={String(auth.uploadsEnabled())} data-user={auth.user()?.id ?? "none"}></span>
{/if}
