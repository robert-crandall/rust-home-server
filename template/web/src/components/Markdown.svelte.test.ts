import { flushSync, mount, unmount } from "svelte";
import { describe, expect, it } from "vitest";
import Markdown from "./Markdown.svelte";

describe("Markdown", () => {
  it("renders block markdown with prose wrapper and updates reactively", () => {
    const host = document.createElement("div");
    document.body.append(host);

    const props = $state({
      source: "See `web` and [PR #32](https://github.com/acme/infra/pull/32)",
      class: "text-sm",
    });
    const app = mount(Markdown, { target: host, props });
    flushSync();

    try {
      const prose = host.querySelector(".md-prose.text-sm");
      expect(prose).not.toBeNull();
      expect(prose?.querySelector("code")?.textContent).toBe("web");
      const link = prose?.querySelector("a");
      expect(link?.getAttribute("href")).toBe("https://github.com/acme/infra/pull/32");
      expect(link?.getAttribute("target")).toBe("_blank");

      props.source = "Source: [Deploy checklist](t3-thread://v2/env-1/thr-2)";
      flushSync();

      const updatedLink = host.querySelector(".md-prose a");
      expect(updatedLink?.getAttribute("href")).toBe("t3code://threads/env-1/thr-2");
      expect(updatedLink?.getAttribute("target")).toBeNull();
    } finally {
      unmount(app);
    }
  });

  it("renders inline markdown in a span without block paragraphs", () => {
    const host = document.createElement("div");
    document.body.append(host);

    const app = mount(Markdown, {
      target: host,
      props: {
        source: "Check **status** for [thread](t3-thread://v2/env-a/thr-b)",
        inline: true,
      },
    });
    flushSync();

    try {
      const inline = host.querySelector("span.md-inline");
      expect(inline).not.toBeNull();
      expect(inline?.querySelector("p")).toBeNull();
      expect(inline?.querySelector("strong")?.textContent).toBe("status");
      expect(inline?.querySelector("a")?.getAttribute("href")).toBe(
        "t3code://threads/env-a/thr-b",
      );
    } finally {
      unmount(app);
    }
  });
});
