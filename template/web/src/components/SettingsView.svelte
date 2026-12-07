<script lang="ts">
  import { onMount } from "svelte";
  import { api, type ApiToken, type CreatedApiToken, type User } from "../lib/api/client";
  import { useAuth } from "../lib/auth.svelte";
  import { useOffline } from "../lib/offline/store.svelte";
  import { useToast } from "../lib/toast.svelte";

  function detectBrowserTimezone(): string | null {
    try {
      const tz = Intl.DateTimeFormat().resolvedOptions().timeZone?.trim();
      if (!tz || tz.toLowerCase() === "local") return null;
      return tz;
    } catch {
      return null;
    }
  }

  function listSupportedTimezones(
    current: string,
    browserTimezone: string | null,
  ): string[] {
    const zones = new Set<string>(["UTC"]);
    if (current) zones.add(current);
    if (browserTimezone) zones.add(browserTimezone);
    try {
      const supported = (
        Intl as unknown as { supportedValuesOf?: (key: string) => string[] }
      ).supportedValuesOf?.("timeZone");
      if (Array.isArray(supported)) {
        for (const tz of supported) {
          if (tz) zones.add(tz);
        }
      }
    } catch {
      // Fallback to UTC + current + detected browser timezone.
    }
    return Array.from(zones).sort();
  }

  let {
    user,
    displayName,
    initials,
    avatarUrl,
    onAvatarError,
    onBack,
  }: {
    user: User;
    displayName: string;
    initials: string;
    avatarUrl: string | null;
    onAvatarError: (url: string) => void;
    onBack: () => void;
  } = $props();

  const auth = useAuth();
  const offline = useOffline();
  const toast = useToast();

  let timezoneError = $state<string | null>(null);
  let tokensLoaded = $state(false);
  let tokens = $state.raw<ApiToken[]>([]);
  let tokenName = $state("");
  let createdToken = $state.raw<CreatedApiToken | null>(null);
  let copyState = $state<{
    tokenId: string;
    status: "copied" | "failed";
  } | null>(null);
  let tokenError = $state<string | null>(null);
  let creating = $state(false);

  const canCopy = $derived(
    typeof navigator !== "undefined" && Boolean(navigator.clipboard?.writeText),
  );
  const currentTimezone = $derived(user.timezone || "UTC");
  const browserTimezone = detectBrowserTimezone();
  const timezoneOptions = $derived(
    listSupportedTimezones(currentTimezone, browserTimezone),
  );
  const timezoneDisabled = $derived(auth.updatingProfile() || !offline.online());

  let headingEl = $state<HTMLHeadingElement | undefined>(undefined);
  let timezoneSelectEl = $state<HTMLSelectElement | undefined>(undefined);
  let tokenLoadSeq = 0;
  let mounted = true;

  async function saveTimezone(nextTimezone: string) {
    const prevTimezone = currentTimezone;
    const expectedUpdatedAt = user.updatedAt || undefined;
    if (!nextTimezone || nextTimezone === prevTimezone) return;

    timezoneError = null;
    const result = await auth.updateProfile({
      timezone: nextTimezone,
      ...(expectedUpdatedAt ? { expectedUpdatedAt } : {}),
    });
    if (!mounted) return;
    if (result.error || !result.user) {
      if (timezoneSelectEl) {
        timezoneSelectEl.value = currentTimezone;
      }
      timezoneError = result.error ?? "Could not update timezone.";
      return;
    }

    const savedTimezone = result.user.timezone;
    const savedUpdatedAt = result.user.updatedAt;
    const undo = expectedUpdatedAt
      ? async () => {
          const undoResult = await auth.updateProfile({
            timezone: prevTimezone,
            expectedUpdatedAt: savedUpdatedAt,
          });
          if (undoResult.error) {
            throw new Error(undoResult.error);
          }
        }
      : undefined;
    toast.showToast(`Timezone set to ${savedTimezone}`, undo);
  }

  async function loadTokens() {
    const seq = ++tokenLoadSeq;
    tokenError = null;
    try {
      const { data, error } = await api.GET("/api/tokens");
      if (!mounted || seq !== tokenLoadSeq) return;
      if (error || !data) {
        tokenError = error?.error ?? "Could not load personal access tokens.";
        return;
      }
      tokens = data;
      tokensLoaded = true;
    } catch {
      if (!mounted || seq !== tokenLoadSeq) return;
      tokenError = "Could not reach the server to load personal access tokens.";
    }
  }

  onMount(() => {
    headingEl?.focus();
    void loadTokens();
    return () => {
      mounted = false;
      ++tokenLoadSeq;
    };
  });

  async function handleCreateToken(e: SubmitEvent) {
    e.preventDefault();
    const trimmed = tokenName.trim();
    if (!trimmed) return;

    creating = true;
    tokenError = null;
    copyState = null;
    try {
      const { data, error } = await api.POST("/api/tokens", {
        body: { name: trimmed },
      });
      if (!mounted) return;
      if (error || !data) {
        tokenError = error?.error ?? "Could not create token.";
        return;
      }
      createdToken = data;
      tokenName = "";
      tokens = [
        {
          id: data.id,
          name: data.name,
          last4: data.last4,
          createdAt: data.createdAt,
          lastUsedAt: null,
        },
        ...tokens.filter((item) => item.id !== data.id),
      ];
      tokensLoaded = true;
      await loadTokens();
    } catch {
      if (!mounted) return;
      tokenError =
        "Could not reach the server while minting the token. Refresh tokens to check existing tokens before retrying.";
    } finally {
      if (mounted) {
        creating = false;
      }
    }
  }

  async function handleRevokeToken(id: string) {
    tokenError = null;
    try {
      const { error } = await api.DELETE("/api/tokens/{id}", {
        params: { path: { id } },
      });
      if (!mounted) return;
      if (error) {
        tokenError = error.error;
        return;
      }
      ++tokenLoadSeq;
      tokens = tokens.filter((item) => item.id !== id);
      if (createdToken?.id === id) {
        createdToken = null;
        copyState = null;
      }
    } catch {
      if (!mounted) return;
      tokenError = "Could not reach the server to revoke that token.";
    }
  }

  async function handleCopyToken(minted: CreatedApiToken) {
    if (!canCopy) return;
    try {
      await navigator.clipboard.writeText(minted.token);
      if (mounted) {
        copyState = { tokenId: minted.id, status: "copied" };
      }
    } catch {
      if (mounted) {
        copyState = { tokenId: minted.id, status: "failed" };
      }
    }
  }
</script>

<div class="flex flex-col gap-6">
  <div class="flex flex-wrap items-center justify-between gap-3">
    <h1
      bind:this={headingEl}
      tabindex="-1"
      class="text-2xl font-bold tracking-tight outline-none"
    >
      Settings
    </h1>
    <button
      type="button"
      class="btn btn-outline btn-sm"
      onclick={() => onBack()}
    >
      Back
    </button>
  </div>

  <section
    class="card card-border bg-base-100 shadow-sm"
    aria-labelledby="account-heading"
  >
    <div class="card-body gap-4">
      <h2 id="account-heading" class="text-base font-semibold">
        Account
      </h2>
      <div class="flex items-center gap-3.5">
        {#if avatarUrl}
          <img
            class="block size-10 shrink-0 rounded-full object-cover"
            src={avatarUrl}
            alt=""
            onerror={() => onAvatarError(avatarUrl)}
          />
        {:else}
          <span
            class="inline-flex size-10 shrink-0 items-center justify-center rounded-full bg-primary text-primary-content text-sm font-bold tracking-wide"
            aria-hidden="true"
          >
            {initials}
          </span>
        {/if}
        <div class="flex flex-col min-w-0">
          <span class="font-semibold truncate">{displayName}</span>
          <span class="text-sm text-muted truncate">{user.email}</span>
        </div>
      </div>

      <div class="border-t border-base-300 pt-4 flex flex-col gap-2">
        <div class="flex flex-col gap-0.5">
          <label class="text-sm font-semibold" for="account-timezone">
            Timezone
          </label>
          <p class="text-xs text-muted">
            Used for dates and daily boundaries.
          </p>
        </div>

        {#if timezoneError}
          <div class="alert alert-error alert-soft text-sm" role="alert">
            {timezoneError}
          </div>
        {/if}

        <div class="flex flex-wrap items-center gap-2.5">
          <select
            bind:this={timezoneSelectEl}
            id="account-timezone"
            class="select w-full sm:max-w-xs"
            value={currentTimezone}
            disabled={timezoneDisabled}
            onchange={(e) => void saveTimezone(e.currentTarget.value)}
          >
            {#each timezoneOptions as tz (tz)}
              <option value={tz} selected={tz === currentTimezone}>
                {tz}
              </option>
            {/each}
          </select>

          {#if browserTimezone && browserTimezone !== currentTimezone}
            <button
              type="button"
              class="btn btn-outline btn-sm"
              disabled={timezoneDisabled}
              onclick={() => void saveTimezone(browserTimezone)}
            >
              Use {browserTimezone}
            </button>
          {/if}
        </div>

        {#if !offline.online()}
          <p class="text-xs text-muted">
            Connect to the server to change your timezone.
          </p>
        {/if}
      </div>
    </div>
  </section>

  <section
    class="card card-border bg-base-100 shadow-sm"
    aria-labelledby="api-tokens-heading"
  >
    <div class="card-body gap-5">
      <div class="flex flex-wrap items-start justify-between gap-3">
        <div class="flex flex-col gap-1">
          <h2 id="api-tokens-heading" class="text-base font-semibold">
            AI &amp; API access
          </h2>
          <p class="text-sm text-muted">
            Personal access tokens for <code class="text-xs">home-app-mcp</code>
          </p>
        </div>
        <button
          type="button"
          class="btn btn-outline btn-xs"
          onclick={() => void loadTokens()}
        >
          Refresh
        </button>
      </div>

      <p class="text-sm text-muted max-w-[62ch]">
        Run <code class="text-xs">make mcp-token</code> on your
        workstation or mint a personal access token below for
        <code class="text-xs">home-app-mcp</code>.
      </p>

      {#if tokenError}
        <div class="alert alert-error alert-soft text-sm" role="alert">
          {tokenError}
        </div>
      {/if}

      {#if createdToken}
        {@const minted = createdToken}
        <div
          class="rounded-box border border-primary/25 bg-primary/10 p-4 flex flex-col gap-2"
          role="status"
        >
          <strong>Copy your new token now (shown once):</strong>
          <div class="flex flex-wrap items-center gap-2.5">
            <code
              class="flex-1 basis-64 rounded-field border border-base-300 bg-base-100 px-2.5 py-2 text-sm overflow-x-auto break-all"
            >
              {minted.token}
            </code>
            {#if canCopy}
              <button
                type="button"
                class="btn btn-outline btn-sm"
                onclick={() => void handleCopyToken(minted)}
              >
                {copyState?.tokenId === minted.id && copyState?.status === "copied"
                  ? "Copied"
                  : "Copy"}
              </button>
            {/if}
          </div>
          {#if copyState?.tokenId === minted.id && copyState?.status === "failed"}
            <p class="text-xs text-error" role="alert">
              Copy failed - select and copy the token manually.
            </p>
          {/if}
          <p class="text-sm text-muted">
            Token
            <strong class="text-base-content">{minted.name}</strong>
            ending in <code class="text-sm">{minted.last4}</code>.
          </p>
        </div>
      {/if}

      <form
        class="flex flex-wrap items-end gap-3"
        onsubmit={(e) => void handleCreateToken(e)}
      >
        <div class="flex flex-col gap-1.5 flex-1 basis-56">
          <label class="text-sm font-semibold" for="new-token-name">
            New token name
          </label>
          <input
            id="new-token-name"
            class="input w-full"
            type="text"
            placeholder="e.g. laptop-mcp"
            required
            maxlength={80}
            value={tokenName}
            oninput={(e) => {
              tokenName = e.currentTarget.value;
            }}
          />
        </div>
        <button
          class="btn btn-primary"
          type="submit"
          disabled={creating}
        >
          {creating ? "Minting..." : "Mint token"}
        </button>
      </form>

      {#if tokens.length > 0}
        <ul
          class="divide-y divide-base-300 border-y border-base-300"
          aria-label="Personal access tokens"
        >
          {#each tokens as tok (tok.id)}
            <li class="token-item flex flex-wrap items-center justify-between gap-4 py-3">
              <div class="flex flex-col gap-0.5">
                <span class="token-name font-semibold text-sm">
                  {tok.name}
                </span>
                <span class="text-xs text-muted">
                  Ends in <code class="text-xs">{tok.last4}</code>
                </span>
              </div>
              <button
                type="button"
                class="btn btn-error btn-outline btn-sm"
                onclick={() => void handleRevokeToken(tok.id)}
              >
                Revoke
              </button>
            </li>
          {/each}
        </ul>
      {:else if tokensLoaded}
        <p class="text-xs text-muted">
          No personal access tokens minted for this account yet.
        </p>
      {/if}
    </div>
  </section>
</div>
