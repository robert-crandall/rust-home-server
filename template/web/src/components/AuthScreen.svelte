<script lang="ts">
  import { onMount } from "svelte";
  import { useAuth } from "../lib/auth.svelte";
  import {
    confirmDiscardInMemoryOutbox,
    isSwUpdateReady,
    registerSwAutoReloadVeto,
    subscribeSwUpdate,
    triggerSwUpdate,
  } from "../lib/offline/store.svelte";
  import ThemePicker from "./ThemePicker.svelte";

  const auth = useAuth();

  let mode = $state<"login" | "register">("login");
  let name = $state("");
  let email = $state("");
  let password = $state("");
  let error = $state<string | null>(null);
  let submitting = $state(false);
  let swUpdateReady = $state(isSwUpdateReady());

  onMount(() => {
    const unsub = subscribeSwUpdate(() => {
      swUpdateReady = true;
    });
    const unregisterVeto = registerSwAutoReloadVeto(
      () =>
        auth.loggingOut() ||
        submitting ||
        Boolean(name || email || password),
    );
    if (isSwUpdateReady()) swUpdateReady = true;
    return () => {
      unsub();
      unregisterVeto();
    };
  });

  function switchMode(next: "login" | "register") {
    mode = next;
    error = null;
  }

  const isRegister = $derived(mode === "register" && auth.registrationOpen());

  const ssoAction = $derived.by((): { href: string; label: string } | null => {
    if (auth.forwardAuthEnabled()) {
      return { href: "/api/auth/reauth", label: "Sign in with Google" };
    }
    if (auth.cloudflareAccessEnabled()) {
      return {
        href: auth.cfAccessExpired() ? "/api/auth/reauth" : "/cdn-cgi/access/login",
        label: "Sign in with Cloudflare Access",
      };
    }
    if (auth.cfAccessExpired()) {
      return { href: "/api/auth/reauth", label: "Sign in again" };
    }
    return null;
  });

  async function handleSubmit(e: SubmitEvent) {
    e.preventDefault();
    error = null;
    submitting = true;

    try {
      const result = isRegister
        ? await auth.register({
            email: email.trim(),
            password,
            name: name.trim() ? name.trim() : null,
          })
        : await auth.login({
            email: email.trim(),
            password,
          });

      if (result.error) {
        error = result.error;
      }
    } catch {
      error = "Could not reach the server.";
    } finally {
      submitting = false;
    }
  }
</script>

<main
  class="min-h-dvh flex flex-col items-center justify-center pt-[calc(1.5rem+env(safe-area-inset-top))] pr-[calc(1.5rem+env(safe-area-inset-right))] pb-[calc(1.5rem+env(safe-area-inset-bottom))] pl-[calc(1.5rem+env(safe-area-inset-left))]"
>
  <section
    class="card card-border bg-base-100 shadow-sm w-full max-w-sm"
    aria-labelledby="auth-heading"
  >
    <div class="card-body gap-5">
      <header class="flex flex-col gap-2">
        <div class="inline-flex items-center gap-2.5 font-bold text-lg tracking-tight">
          <img class="size-7 rounded-md shrink-0" src="/icon-192.png" alt="" />
          <span>Home App</span>
        </div>
        <h1 id="auth-heading" class="text-2xl font-bold leading-tight">
          {isRegister ? "Create account" : "Sign in"}
        </h1>
        <p class="text-sm text-muted">
          {isRegister
            ? "Create an account to get started."
            : "Sign in to your account."}
        </p>
      </header>

      {#if error}
        <div class="alert alert-error alert-soft text-sm" role="alert">
          {error}
        </div>
      {/if}

      {#if ssoAction}
        <a
          href={ssoAction.href}
          class="btn btn-primary w-full"
          onclick={(e) => {
            if (!confirmDiscardInMemoryOutbox("Signing in again")) {
              e.preventDefault();
            }
          }}
        >
          {ssoAction.label}
        </a>
      {/if}

      {#if !auth.forwardAuthEnabled() && !(auth.cloudflareAccessEnabled() && !auth.registrationOpen()) && !auth.cfAccessExpired()}
        <form class="flex flex-col gap-4" onsubmit={(e) => void handleSubmit(e)}>
          {#if isRegister}
            <div class="flex flex-col gap-1.5">
              <label class="text-sm font-semibold" for="auth-name">
                Name (optional)
              </label>
              <input
                id="auth-name"
                class="input w-full"
                type="text"
                autocomplete="name"
                value={name}
                oninput={(e) => {
                  name = e.currentTarget.value;
                }}
              />
            </div>
          {/if}

          <div class="flex flex-col gap-1.5">
            <label class="text-sm font-semibold" for="auth-email">
              Email
            </label>
            <input
              id="auth-email"
              class="input w-full"
              type="email"
              required
              autocomplete="email"
              value={email}
              oninput={(e) => {
                email = e.currentTarget.value;
              }}
            />
          </div>

          <div class="flex flex-col gap-1.5">
            <label class="text-sm font-semibold" for="auth-password">
              Password
            </label>
            <input
              id="auth-password"
              class="input w-full"
              type="password"
              required
              minlength={isRegister ? 8 : 1}
              autocomplete={isRegister ? "new-password" : "current-password"}
              value={password}
              oninput={(e) => {
                password = e.currentTarget.value;
              }}
            />
            {#if isRegister}
              <span class="text-xs text-muted">At least 8 characters.</span>
            {/if}
          </div>

          <button
            class="btn btn-primary w-full"
            type="submit"
            disabled={submitting}
          >
            {submitting
              ? isRegister
                ? "Creating account..."
                : "Signing in..."
              : isRegister
                ? "Create account"
                : "Sign in"}
          </button>
        </form>

        {#if auth.registrationOpen()}
          <div>
            {#if isRegister}
              <button
                type="button"
                class="link link-primary text-sm font-semibold"
                onclick={() => switchMode("login")}
              >
                Already have an account? Sign in
              </button>
            {:else}
              <button
                type="button"
                class="link link-primary text-sm font-semibold"
                onclick={() => switchMode("register")}
              >
                Need an account? Create one
              </button>
            {/if}
          </div>
        {/if}
      {/if}
    </div>
  </section>

  <footer class="mt-4 flex items-center justify-between gap-3 w-full max-w-sm text-sm text-muted">
    {#if swUpdateReady}
      <button
        type="button"
        class="inline-flex items-center gap-1.5 text-sm text-muted hover:text-base-content cursor-pointer bg-transparent border-0 p-0"
        onclick={() => triggerSwUpdate()}
      >
        <span class="size-2 shrink-0 rounded-full bg-primary" aria-hidden="true"></span>
        <span>Update ready - reload</span>
      </button>
    {:else}
      <span>Self-hosted homelab portal</span>
    {/if}
    <ThemePicker />
  </footer>
</main>
