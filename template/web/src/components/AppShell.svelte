<script lang="ts">
  import type { User } from "../lib/api/client";
  import { useAuth } from "../lib/auth.svelte";
  import AppShellContent from "./AppShellContent.svelte";
  import OfflineProvider from "./OfflineProvider.svelte";
  import ToastProvider from "./ToastProvider.svelte";

  let { user }: { user: User } = $props();

  const auth = useAuth();
</script>

<OfflineProvider
  userId={user.id}
  verified={auth.verified()}
  cfAccessExpired={auth.cfAccessExpired()}
  onRevalidate={() => auth.revalidate()}
  onUnauthorized={() => auth.markUnauthorized()}
  onUserMismatch={() => void auth.revalidate()}
  onCloudflareAccessExpired={() => auth.markCfAccessExpired()}
>
  <ToastProvider>
    <AppShellContent {user} />
  </ToastProvider>
</OfflineProvider>
