<script lang="ts">
  import { renderMarkdown } from "../lib/markdown";

  let {
    source,
    inline = false,
    class: className,
  }: {
    source: string;
    inline?: boolean;
    class?: string;
  } = $props();

  const html = $derived(renderMarkdown(source, { inline }));
</script>

{#if inline}
  <span class={["md-inline", className]}>{@html html}</span>
{:else}
  <div class={["md-prose", className]}>{@html html}</div>
{/if}
