<script lang="ts">
  import { onMount, untrack, type Snippet } from "svelte";
  import type { OutboxItem } from "../lib/offline/storage";
  import {
    createOfflineStore,
    setOfflineContext,
  } from "../lib/offline/store.svelte";

  let {
    userId,
    verified,
    cfAccessExpired = false,
    onRevalidate,
    onReconcileUncached,
    onUnauthorized,
    onUserMismatch,
    onCloudflareAccessExpired,
    children,
  }: {
    userId: string;
    verified: boolean;
    cfAccessExpired?: boolean;
    onRevalidate?: () => Promise<void>;
    onReconcileUncached?: (item: OutboxItem, response: Response) => Promise<void>;
    onUnauthorized?: () => void;
    onUserMismatch?: () => void;
    onCloudflareAccessExpired?: () => void;
    children: Snippet;
  } = $props();

  const store = createOfflineStore({
    getOnRevalidate: () => onRevalidate,
    getOnReconcileUncached: () => onReconcileUncached,
    getOnUnauthorized: () => onUnauthorized,
    getOnUserMismatch: () => onUserMismatch,
    getOnCloudflareAccessExpired: () => onCloudflareAccessExpired,
  });
  setOfflineContext(store);

  let lastUserId = untrack(() => userId);
  untrack(() => {
    store.setAuthState(verified, Boolean(cfAccessExpired));
    store.startForUser(lastUserId);
  });

  $effect(() => {
    const nextUserId = userId;
    if (nextUserId === lastUserId) return;
    lastUserId = nextUserId;
    untrack(() => store.startForUser(nextUserId));
  });

  $effect(() => {
    const nextVerified = verified;
    const nextCfExpired = Boolean(cfAccessExpired);
    untrack(() => store.setAuthState(nextVerified, nextCfExpired));
  });

  onMount(() => store.attachListeners());
</script>

{@render children()}
