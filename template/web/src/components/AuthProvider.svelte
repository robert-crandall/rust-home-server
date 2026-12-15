<script lang="ts">
  import { onMount, type Snippet } from "svelte";
  import { createAuthStore, setAuthContext } from "../lib/auth.svelte";
  import { registerSwAutoReloadVeto } from "../lib/offline/store.svelte";

  let { children }: { children: Snippet } = $props();

  const store = createAuthStore();
  setAuthContext(store);

  onMount(() => {
    const stopAuth = store.start();
    const unregisterVeto = registerSwAutoReloadVeto(() => store.loggingOut());
    return () => {
      unregisterVeto();
      stopAuth();
    };
  });
</script>

{@render children()}
