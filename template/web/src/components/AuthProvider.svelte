<script lang="ts">
  import { onMount, type Snippet } from "svelte";
  import { createAuthStore, setAuthContext } from "../lib/auth.svelte";

  let { children }: { children: Snippet } = $props();

  const store = createAuthStore();
  setAuthContext(store);

  onMount(() => store.start());
</script>

{@render children()}
