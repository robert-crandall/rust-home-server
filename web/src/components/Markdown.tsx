import type { JSX } from "@solidjs/web";
import { createMemo, Show } from "solid-js";
import { renderMarkdown } from "../lib/markdown";

export interface MarkdownProps {
  source: string;
  inline?: boolean;
  class?: string;
}

export function Markdown(props: MarkdownProps): JSX.Element {
  const html = createMemo(() => renderMarkdown(props.source, { inline: props.inline }));

  return (
    <Show
      when={props.inline}
      fallback={<div class={["md-prose", props.class]} innerHTML={html()} />}
    >
      <span class={["md-inline", props.class]} innerHTML={html()} />
    </Show>
  );
}
