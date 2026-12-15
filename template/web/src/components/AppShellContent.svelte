<script lang="ts">
  import type { User } from "../lib/api/client";
  import { useAuth } from "../lib/auth.svelte";
  import { useOffline } from "../lib/offline/store.svelte";
  import OfflineStatusBar from "./OfflineStatusBar.svelte";
  import SettingsView from "./SettingsView.svelte";
  import ThemePicker from "./ThemePicker.svelte";

  let { user }: { user: User } = $props();

  const auth = useAuth();
  const offline = useOffline();

  let view = $state<"home" | "settings">("home");
  let logoutError = $state<string | null>(null);
  let confirmLogout = $state(false);
  let failedAvatarUrl = $state<string | null>(null);
  let profileBtn = $state<HTMLButtonElement | undefined>(undefined);

  const unsyncedCount = $derived(offline.pendingCount() + offline.attentionCount());
  const displayName = $derived(user.name || user.email);
  const avatarUrl = $derived(
    user.avatarUrl && failedAvatarUrl !== user.avatarUrl ? user.avatarUrl : null,
  );
  const initials = $derived.by(() => {
    const parts = displayName
      .trim()
      .split(/[\s@._-]+/)
      .filter(Boolean);
    if (parts.length === 0) return "?";
    if (parts.length === 1) {
      return Array.from(parts[0]).slice(0, 2).join("").toUpperCase();
    }
    return (
      Array.from(parts[0])[0] + Array.from(parts[parts.length - 1])[0]
    ).toUpperCase();
  });

  async function performLogout() {
    confirmLogout = false;
    logoutError = null;
    const result = await auth.logout();
    if (result.error) {
      logoutError = result.error;
    }
  }

  async function handleLogoutClick() {
    logoutError = null;
    const outbox = offline.outbox();
    try {
      await outbox?.reloadFromStorage();
    } catch {
      // Storage read failed; proceed with current snapshot so sign-out is never blocked.
    }
    const snap = outbox?.getSnapshot();
    const durableUnsynced = (snap?.pendingCount ?? 0) + (snap?.attentionCount ?? 0);
    if (durableUnsynced > 0) {
      confirmLogout = true;
      return;
    }
    await performLogout();
  }
</script>

<div class="min-h-dvh flex flex-col">
  <header
    class="navbar bg-base-100 border-b border-base-300 min-h-0 pt-[calc(0.5rem+env(safe-area-inset-top))] pl-[env(safe-area-inset-left)] pr-[env(safe-area-inset-right)]"
  >
    <div
      class="mx-auto w-full max-w-4xl px-5 py-3 flex flex-wrap items-center justify-between gap-4"
    >
      <button
        type="button"
        class="inline-flex items-center gap-2.5 font-bold text-lg tracking-tight bg-transparent border-0 p-0 text-base-content cursor-pointer rounded-md hover:opacity-80"
        onclick={() => {
          view = "home";
        }}
      >
        <img class="size-7 rounded-md shrink-0" src="/icon-192.png" alt="" />
        <span>Home App</span>
      </button>

      <div class="flex flex-wrap items-center gap-3">
        <button
          bind:this={profileBtn}
          type="button"
          class={[
            "user-profile-trigger inline-flex items-center gap-2 rounded-full border py-1 ps-1 pe-3 text-sm text-base-content cursor-pointer transition-colors",
            view === "settings"
              ? "bg-primary/10 border-primary/40 font-medium"
              : "bg-base-200 border-base-300 hover:bg-base-300/60",
          ]}
          title={offline.swUpdateReady()
            ? `Settings (${user.email}) - update ready`
            : `Settings (${user.email})`}
          aria-label={offline.swUpdateReady()
            ? `Account settings for ${displayName} (update ready)`
            : `Account settings for ${displayName}`}
          aria-current={view === "settings" ? "page" : undefined}
          onclick={() => {
            view = "settings";
          }}
        >
          <span class="relative inline-flex shrink-0">
            {#if avatarUrl}
              <img
                class="user-avatar block size-6 shrink-0 rounded-full object-cover"
                src={avatarUrl}
                alt=""
                onerror={() => {
                  failedAvatarUrl = avatarUrl;
                }}
              />
            {:else}
              <span
                class="user-avatar-fallback inline-flex size-6 shrink-0 items-center justify-center rounded-full bg-primary text-primary-content text-[11px] font-bold tracking-wide"
                aria-hidden="true"
              >
                {initials}
              </span>
            {/if}
            {#if offline.swUpdateReady()}
              <span
                class="sw-update-dot absolute -top-0.5 -end-0.5 size-2 rounded-full bg-primary ring-2 ring-base-200"
                aria-hidden="true"
              ></span>
            {/if}
          </span>
          <span>{displayName}</span>
        </button>
        <ThemePicker />
        <button
          type="button"
          class="btn btn-outline btn-sm"
          disabled={!offline.ready()}
          onclick={() => void handleLogoutClick()}
        >
          Sign out
        </button>
      </div>
    </div>
  </header>

  <main
    class="mx-auto w-full max-w-4xl pt-8 pb-[calc(3.5rem+env(safe-area-inset-bottom))] pl-[calc(1.25rem+env(safe-area-inset-left))] pr-[calc(1.25rem+env(safe-area-inset-right))] flex flex-col gap-6"
  >
    <OfflineStatusBar />

    {#if confirmLogout}
      <div
        class="alert alert-warning alert-soft text-sm flex flex-wrap items-center justify-between gap-3"
        role="alert"
      >
        <span>
          You have {unsyncedCount} unsynced {unsyncedCount === 1 ? "change" : "changes"} on this device. Signing out will discard {unsyncedCount === 1 ? "it" : "them"}.
        </span>
        <div class="flex items-center gap-2">
          <button
            type="button"
            class="btn btn-error btn-xs"
            onclick={() => void performLogout()}
          >
            Discard &amp; sign out
          </button>
          <button
            type="button"
            class="btn btn-ghost btn-xs"
            onclick={() => {
              confirmLogout = false;
            }}
          >
            Cancel
          </button>
        </div>
      </div>
    {/if}

    {#if logoutError}
      <div class="alert alert-error alert-soft text-sm" role="alert">
        {logoutError}
      </div>
    {/if}

    {#if view === "settings"}
      <SettingsView
        {user}
        {displayName}
        {initials}
        {avatarUrl}
        onAvatarError={(url) => {
          failedAvatarUrl = url;
        }}
        onBack={() => {
          view = "home";
          profileBtn?.focus();
        }}
      />
    {:else}
      <section
        class="card card-border bg-base-100 shadow-sm"
        aria-labelledby="focus-heading"
      >
        <div class="card-body gap-3">
          <span class="badge badge-soft badge-primary text-xs font-semibold uppercase tracking-wider">
            Homelab starter
          </span>
          <h1 id="focus-heading" class="text-2xl font-bold tracking-tight">
            Ready for Home App
          </h1>
          <p class="text-muted max-w-[62ch]">
            Signed in as
            <strong class="text-base-content">{displayName}</strong>. Replace
            this view with your application features.
          </p>
        </div>
      </section>
    {/if}
  </main>
</div>
