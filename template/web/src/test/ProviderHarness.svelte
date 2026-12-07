<script lang="ts">
  import AuthProvider from "../components/AuthProvider.svelte";
  import OfflineProvider from "../components/OfflineProvider.svelte";
  import ToastProvider from "../components/ToastProvider.svelte";
  import type { AuthStore } from "../lib/auth.svelte";
  import type { OfflineStore } from "../lib/offline/store.svelte";
  import type { ToastStore } from "../lib/toast.svelte";
  import ContextReader from "./ContextReader.svelte";

  let {
    provider,
    userId = "test-user",
    verified = true,
    onAuth,
    onOffline,
    onToast,
  }: {
    provider: "auth" | "offline" | "toast";
    userId?: string;
    verified?: boolean;
    onAuth?: (store: AuthStore) => void;
    onOffline?: (store: OfflineStore) => void;
    onToast?: (store: ToastStore) => void;
  } = $props();
</script>

{#if provider === "auth"}
  <AuthProvider>
    <ContextReader kind="auth" {onAuth} />
  </AuthProvider>
{:else if provider === "offline"}
  <OfflineProvider {userId} {verified}>
    <ContextReader kind="offline" {onOffline} />
  </OfflineProvider>
{:else}
  <ToastProvider>
    <ContextReader kind="toast" {onToast} />
  </ToastProvider>
{/if}
