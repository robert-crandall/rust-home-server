<script lang="ts">
  import AppShell from "./components/AppShell.svelte";
  import AuthScreen from "./components/AuthScreen.svelte";
  import { useAuth } from "./lib/auth.svelte";

  const auth = useAuth();
</script>

{#if !auth.ready()}
  <div class="min-h-dvh flex items-center justify-center text-muted">
    Loading workspace...
  </div>
{:else if auth.user()}
  {@const signedInUser = auth.user()!}
  {#key signedInUser.id}
    <AppShell user={signedInUser} />
  {/key}
{:else}
  <AuthScreen />
{/if}
