import { render } from "@solidjs/web";
import { createSignal, flush } from "solid-js";
import { describe, expect, it } from "vitest";
import { Markdown } from "./Markdown";

describe("Markdown", () => {
  it("renders block markdown with prose wrapper and updates reactively", () => {
    const host = document.createElement("div");
    document.body.append(host);

    const [source, setSource] = createSignal("See `print` and [PR #32](https://github.com/robert-crandall/homelab/pull/32)");
    const dispose = render(() => <Markdown source={source()} class="text-sm" />, host);
    flush();

    try {
      const prose = host.querySelector(".md-prose.text-sm");
      expect(prose).not.toBeNull();
      expect(prose?.querySelector("code")?.textContent).toBe("print");
      const link = prose?.querySelector("a");
      expect(link?.getAttribute("href")).toBe("https://github.com/robert-crandall/homelab/pull/32");
      expect(link?.getAttribute("target")).toBe("_blank");

      setSource("Source: [AirPrint](t3-thread://v2/env-1/thr-2)");
      flush();

      const updatedLink = host.querySelector(".md-prose a");
      expect(updatedLink?.getAttribute("href")).toBe("t3code://threads/env-1/thr-2");
      expect(updatedLink?.getAttribute("target")).toBeNull();
    } finally {
      dispose();
    }
  });

  it("renders inline markdown in a span without block paragraphs", () => {
    const host = document.createElement("div");
    document.body.append(host);

    const dispose = render(
      () => <Markdown source="Check **status** for [thread](t3-thread://v2/env-a/thr-b)" inline />,
      host,
    );
    flush();

    try {
      const inline = host.querySelector("span.md-inline");
      expect(inline).not.toBeNull();
      expect(inline?.querySelector("p")).toBeNull();
      expect(inline?.querySelector("strong")?.textContent).toBe("status");
      expect(inline?.querySelector("a")?.getAttribute("href")).toBe("t3code://threads/env-a/thr-b");
    } finally {
      dispose();
    }
  });
});
