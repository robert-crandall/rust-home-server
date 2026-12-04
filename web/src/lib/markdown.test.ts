import { describe, expect, it } from "vitest";
import { renderMarkdown } from "./markdown";

function parseHtml(html: string): HTMLDivElement {
  const container = document.createElement("div");
  container.innerHTML = html;
  return container;
}

describe("renderMarkdown", () => {
  it("renders the user example with inline code, external link, and rewritten t3-thread link", () => {
    const input =
      "Komodo should pick up the `print` stack on `mediastation` within ~5 minutes of [robert-crandall/homelab#32](https://github.com/robert-crandall/homelab/pull/32) merging. Verify live mDNS coexistence with Unraid's `avahi-daemon` and physical label output on `KNAON Y486AP-AirPrint`. Source thread: [AirPrint Label Crop Service](t3-thread://v2/21341d44-81e3-497a-bc17-532e2447e4fb/e73c7187-cc4a-4631-a76c-0cbf3d9d4068)";

    const root = parseHtml(renderMarkdown(input));
    const codes = Array.from(root.querySelectorAll("code")).map((el) => el.textContent);
    expect(codes).toEqual(["print", "mediastation", "avahi-daemon", "KNAON Y486AP-AirPrint"]);
    expect(root.querySelector("del")).toBeNull();

    const links = Array.from(root.querySelectorAll("a"));
    expect(links).toHaveLength(2);

    const ghLink = links[0]!;
    expect(ghLink.textContent).toBe("robert-crandall/homelab#32");
    expect(ghLink.getAttribute("href")).toBe("https://github.com/robert-crandall/homelab/pull/32");
    expect(ghLink.getAttribute("target")).toBe("_blank");
    expect(ghLink.getAttribute("rel")).toBe("noopener noreferrer");

    const t3Link = links[1]!;
    expect(t3Link.textContent).toBe("AirPrint Label Crop Service");
    expect(t3Link.getAttribute("href")).toBe(
      "t3code://threads/21341d44-81e3-497a-bc17-532e2447e4fb/e73c7187-cc4a-4631-a76c-0cbf3d9d4068",
    );
    expect(t3Link.getAttribute("target")).toBeNull();
    expect(t3Link.getAttribute("rel")).toBeNull();
  });

  it("supports GFM blocks: headings, lists, task lists, tables, blockquotes, fenced code, and double-tilde strikethrough", () => {
    const input = [
      "## Heading",
      "",
      "Line 1",
      "Line 2 with ~5 minutes, ~draft~, and 10~15 min plus ~~done~~",
      "",
      "- [x] Checked item",
      "- [ ] Unchecked item",
      "",
      "> Quoted text",
      "",
      "| Col A | Col B |",
      "| :--- | ---: |",
      "| left | right |",
      "",
      "```ts",
      "const x = 1 < 2;",
      "```",
    ].join("\n");

    const root = parseHtml(renderMarkdown(input));
    expect(root.querySelector("h2")?.textContent).toBe("Heading");
    expect(root.querySelector("p br")).not.toBeNull();
    expect(root.querySelectorAll("del")).toHaveLength(1);
    expect(root.querySelector("del")?.textContent).toBe("done");
    expect(root.textContent).toContain("~5 minutes, ~draft~, and 10~15 min");

    const checkboxes = Array.from(root.querySelectorAll<HTMLInputElement>('input[type="checkbox"]'));
    expect(checkboxes).toHaveLength(2);
    expect(checkboxes[0]!.disabled).toBe(true);
    expect(checkboxes[0]!.checked).toBe(true);
    expect(checkboxes[1]!.disabled).toBe(true);
    expect(checkboxes[1]!.checked).toBe(false);

    expect(root.querySelector("blockquote")?.textContent?.trim()).toBe("Quoted text");
    expect(root.querySelector(".md-table-wrap > table")).not.toBeNull();
    expect(root.querySelector("th[align='right']")?.textContent).toBe("Col B");
    expect(root.querySelector("pre > code")?.textContent).toContain("const x = 1 < 2;");
  });

  it("renders inline mode without wrapping paragraphs", () => {
    const html = renderMarkdown("Check **bold**, `code`, and [link](https://example.com)", {
      inline: true,
    });
    const root = parseHtml(html);
    expect(root.querySelector("p")).toBeNull();
    expect(root.querySelector("strong")?.textContent).toBe("bold");
    expect(root.querySelector("code")?.textContent).toBe("code");
    expect(root.querySelector("a")?.getAttribute("href")).toBe("https://example.com/");
  });

  it("escapes raw HTML including nested raw blocks so scripts and tags never execute", () => {
    const input =
      "Use <owner>/<repo>, <code><img/src=x></code>, <script>alert(1)</script>, and <img src=x onerror=alert(1)>";
    const root = parseHtml(renderMarkdown(input));
    expect(root.querySelector("script")).toBeNull();
    expect(root.querySelector("img")).toBeNull();
    expect(root.textContent).toContain("<owner>/<repo>");
    expect(root.textContent).toContain("<code><img/src=x></code>");
    expect(root.textContent).toContain("<script>alert(1)</script>");
  });

  it("blocks unsafe link schemes, protocol-relative URLs, non-thread t3code actions, and malformed t3-thread links", () => {
    const cases = [
      "[js](javascript:alert(1))",
      "[js-upper](JaVaScRiPt:alert(1))",
      "[js-entity](&#106;avascript:alert(1))",
      "[vb](vbscript:msgbox(1))",
      "[data](data:text/html,<script>alert(1)</script>)",
      "[file](file:///etc/passwd)",
      "[proto-rel](//evil.example/phish)",
      "[t3-v1](t3-thread://v1/only-thread)",
      "[t3-short](t3-thread://v2/only-env)",
      "[t3-extra](t3-thread://v2/env/thread/extra)",
      "[t3-traversal](t3-thread://v2/../thread)",
      "[t3-enc-dot](t3-thread://v2/%2e%2e/thread)",
      "[t3-enc-slash](t3-thread://v2/env/a%2Fb)",
      "[t3-query](t3-thread://v2/env/thread?x=1)",
      "[t3-pair](t3code://pair?pairingUrl=https://attacker.example)",
      "[t3-new](t3code://new?prompt=evil)",
    ];

    for (const md of cases) {
      const root = parseHtml(renderMarkdown(md));
      const anchor = root.querySelector("a");
      expect(anchor?.getAttribute("href"), `expected href stripped for ${md}`).toBeNull();
    }
  });

  it("allows canonical t3code://threads, mailto:, tel:, relative paths, and same-origin URLs without target=_blank", () => {
    const sameOriginUrl = `${window.location.origin}/settings`;
    const input = [
      "[Direct](t3code://threads/env-1/thread-1)",
      "[Case](T3-THREAD://v2/env-2/thread-2)",
      "[Mail](mailto:test@example.com)",
      "[Phone](tel:+15551234567)",
      "[RootRel](/queues/42)",
      "[PathRel](docs/readme.md)",
      "[NumRel](queues/42)",
      "[Hash](#section)",
      `[SameOrigin](${sameOriginUrl})`,
    ].join(" ");

    const root = parseHtml(renderMarkdown(input));
    const links = Array.from(root.querySelectorAll("a"));
    expect(links.map((a) => a.getAttribute("href"))).toEqual([
      "t3code://threads/env-1/thread-1",
      "t3code://threads/env-2/thread-2",
      "mailto:test@example.com",
      "tel:+15551234567",
      "/queues/42",
      "docs/readme.md",
      "queues/42",
      "#section",
      sameOriginUrl,
    ]);
    for (const link of links) {
      expect(link.getAttribute("target")).toBeNull();
      expect(link.getAttribute("rel")).toBeNull();
    }
  });

  it("sanitizes images with lazy loading and no-referrer while blocking unsafe image schemes", () => {
    const root = parseHtml(
      renderMarkdown(
        "![ok](https://example.com/pic.png) ![bad](javascript:alert(1)) ![data](data:image/svg+xml,<svg/>)",
      ),
    );
    const imgs = Array.from(root.querySelectorAll("img"));
    expect(imgs[0]?.getAttribute("src")).toBe("https://example.com/pic.png");
    expect(imgs[0]?.getAttribute("loading")).toBe("lazy");
    expect(imgs[0]?.getAttribute("referrerpolicy")).toBe("no-referrer");
    expect(imgs[1]?.getAttribute("src")).toBeNull();
    expect(imgs[2]?.getAttribute("src")).toBeNull();
  });

  it("returns empty string for empty input", () => {
    expect(renderMarkdown("")).toBe("");
    expect(renderMarkdown("", { inline: true })).toBe("");
  });
});
