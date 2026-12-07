<script module lang="ts">
  import type { ThemeChoice, ThemePreference } from "../env";

  const FALLBACK_CHOICES: ThemeChoice[] = [
    { value: "system", label: "System" },
    { value: "light", label: "Light" },
    { value: "dark", label: "Dark" },
  ];

  const listeners = new Set<(next: ThemePreference) => void>();
</script>

<script lang="ts">
  import { onMount } from "svelte";

  const choices = $derived(window.appTheme?.choices ?? FALLBACK_CHOICES);
  let theme = $state<ThemePreference>(window.appTheme?.get() ?? "system");

  onMount(() => {
    const sync = (next: ThemePreference) => {
      theme = next;
    };
    listeners.add(sync);
    return () => {
      listeners.delete(sync);
    };
  });

  function handleChange(next: ThemePreference) {
    window.appTheme?.set(next);
    theme = next;
    for (const notify of listeners) {
      notify(next);
    }
  }
</script>

<select
  class="select select-sm w-auto"
  aria-label="Color theme"
  value={theme}
  onchange={(e) => handleChange(e.currentTarget.value as ThemePreference)}
>
  {#each choices as choice (choice.value)}
    <option value={choice.value}>{choice.label}</option>
  {/each}
</select>
