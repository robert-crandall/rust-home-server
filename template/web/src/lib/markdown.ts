import createDOMPurify, { type Config as DOMPurifyConfig, type DOMPurify } from "dompurify";
import { Marked, Renderer } from "marked";

export interface RenderMarkdownOptions {
  inline?: boolean;
}

const ALLOWED_LINK_PROTOCOLS = new Set(["http:", "https:", "mailto:", "tel:", "t3code:"]);
const ALLOWED_IMAGE_PROTOCOLS = new Set(["http:", "https:"]);

// Match DOMPurify's default safe-URI pattern, narrowed to our allowed schemes
// plus `t3-thread:` so `afterSanitizeAttributes` can rewrite valid v2 links.
const ALLOWED_URI_REGEXP =
  /^(?:(?:https?|mailto|tel|t3code|t3-thread):|[^a-z]|[a-z+.\-]+(?:[^a-z+.\-:]|$))/i;

const T3_THREAD_V2_PREFIX = /^t3-thread:\/\/v2\//i;
const T3_CODE_THREADS_PREFIX = /^t3code:\/\/threads\//i;
const T3_SEGMENT_PATTERN = /^(?:[A-Za-z0-9._~:@!$&'()*+,;=-]|%[0-9A-Fa-f]{2})+$/;
const CONTROL_CHAR_PATTERN = /[\u0000-\u001f\u007f]/;
const SCHEME_PREFIX_PATTERN = /^[a-zA-Z][a-zA-Z0-9+.-]*:/;

const SANITIZE_CONFIG: DOMPurifyConfig = {
  USE_PROFILES: { html: true },
  FORBID_TAGS: [
    "style",
    "form",
    "button",
    "select",
    "textarea",
    "option",
    "optgroup",
    "fieldset",
    "iframe",
    "object",
    "embed",
    "audio",
    "video",
    "source",
    "track",
  ],
  FORBID_ATTR: ["style"],
  ALLOW_DATA_ATTR: false,
  ALLOWED_URI_REGEXP,
};

function escapeHtml(text: string): string {
  return text
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

function isValidT3Segment(segment: string): boolean {
  if (!segment || !T3_SEGMENT_PATTERN.test(segment)) {
    return false;
  }
  let decoded: string;
  try {
    decoded = decodeURIComponent(segment);
  } catch {
    return false;
  }
  if (
    !decoded ||
    decoded === "." ||
    decoded === ".." ||
    decoded.includes("/") ||
    decoded.includes("\\") ||
    CONTROL_CHAR_PATTERN.test(decoded)
  ) {
    return false;
  }
  return true;
}

function normalizeT3ThreadHref(raw: string): string | null {
  let prefixLength: number;
  if (T3_THREAD_V2_PREFIX.test(raw)) {
    prefixLength = "t3-thread://v2/".length;
  } else if (T3_CODE_THREADS_PREFIX.test(raw)) {
    prefixLength = "t3code://threads/".length;
  } else {
    return null;
  }
  const parts = raw.slice(prefixLength).split("/");
  if (parts.length !== 2) {
    return null;
  }
  const [environmentId, threadId] = parts;
  if (!environmentId || !threadId || !isValidT3Segment(environmentId) || !isValidT3Segment(threadId)) {
    return null;
  }
  return `t3code://threads/${environmentId}/${threadId}`;
}

function getBaseOrigin(): string {
  if (typeof window !== "undefined" && window.location?.origin && window.location.origin !== "null") {
    return window.location.origin;
  }
  return "https://example.invalid";
}

interface NormalizedUrl {
  url: string;
  external: boolean;
}

function normalizeUrl(rawUrl: string, allowedProtocols: Set<string>): NormalizedUrl | null {
  const trimmed = rawUrl.trim();
  if (!trimmed || CONTROL_CHAR_PATTERN.test(trimmed)) {
    return null;
  }

  if (allowedProtocols.has("t3code:") && (/^t3-thread:/i.test(trimmed) || /^t3code:/i.test(trimmed))) {
    const rewritten = normalizeT3ThreadHref(trimmed);
    return rewritten ? { url: rewritten, external: false } : null;
  }

  if (trimmed.startsWith("//") || trimmed.startsWith("/\\") || trimmed.startsWith("\\")) {
    return null;
  }

  const baseOrigin = getBaseOrigin();

  if (SCHEME_PREFIX_PATTERN.test(trimmed)) {
    let parsed: URL;
    try {
      parsed = new URL(trimmed);
    } catch {
      return null;
    }
    if (!allowedProtocols.has(parsed.protocol)) {
      return null;
    }
    const isHttp = parsed.protocol === "http:" || parsed.protocol === "https:";
    return {
      url: parsed.href,
      external: isHttp && parsed.origin !== baseOrigin,
    };
  }

  // Relative URL or fragment: verify it resolves strictly on the same origin.
  try {
    const resolved = new URL(trimmed, `${baseOrigin}/`);
    if (resolved.origin !== baseOrigin) {
      return null;
    }
    if (resolved.protocol !== "http:" && resolved.protocol !== "https:") {
      return null;
    }
  } catch {
    return null;
  }

  return { url: trimmed, external: false };
}

const markdownParser = new Marked({
  gfm: true,
  breaks: true,
  async: false,
});

markdownParser.use({
  tokenizer: {
    del(src) {
      return src.startsWith("~~") ? false : undefined;
    },
  },
  renderer: {
    html(token) {
      return escapeHtml(token.text);
    },
    text(token) {
      if ("escaped" in token && token.escaped) {
        return escapeHtml(token.text);
      }
      return Renderer.prototype.text.call(this, token);
    },
    table(token) {
      const tableHtml = Renderer.prototype.table.call(this, token);
      return `<div class="md-table-wrap">${tableHtml}</div>`;
    },
  },
});

let cachedWindow: Window | null = null;
let cachedPurifier: DOMPurify | null = null;

function getPurifier(): DOMPurify | null {
  if (typeof window === "undefined") {
    return null;
  }
  if (cachedWindow === window && cachedPurifier) {
    return cachedPurifier;
  }
  const purifier = createDOMPurify(window);
  if (!purifier.isSupported) {
    return null;
  }

  purifier.addHook("afterSanitizeAttributes", (node) => {
    const tag = node.tagName;
    if (tag === "A") {
      const rawHref = node.getAttribute("href");
      if (rawHref !== null) {
        const normalized = normalizeUrl(rawHref, ALLOWED_LINK_PROTOCOLS);
        if (!normalized) {
          node.removeAttribute("href");
          node.removeAttribute("target");
          node.removeAttribute("rel");
        } else {
          node.setAttribute("href", normalized.url);
          if (normalized.external) {
            node.setAttribute("target", "_blank");
            node.setAttribute("rel", "noopener noreferrer");
          } else {
            node.removeAttribute("target");
            node.removeAttribute("rel");
          }
        }
      }
      return;
    }

    if (tag === "IMG") {
      const rawSrc = node.getAttribute("src");
      if (rawSrc !== null) {
        const normalized = normalizeUrl(rawSrc, ALLOWED_IMAGE_PROTOCOLS);
        if (!normalized) {
          node.removeAttribute("src");
        } else {
          node.setAttribute("src", normalized.url);
          node.setAttribute("loading", "lazy");
          node.setAttribute("referrerpolicy", "no-referrer");
        }
      }
      return;
    }

    if (tag === "INPUT") {
      if (node.getAttribute("type")?.toLowerCase() !== "checkbox") {
        node.parentNode?.removeChild(node);
        return;
      }
      node.setAttribute("disabled", "");
      node.removeAttribute("name");
      node.removeAttribute("value");
      node.removeAttribute("form");
      node.removeAttribute("formaction");
      node.removeAttribute("autofocus");
    }
  });

  cachedWindow = window;
  cachedPurifier = purifier;
  return purifier;
}

export function renderMarkdown(source: string, options?: RenderMarkdownOptions): string {
  if (!source) {
    return "";
  }
  const purifier = getPurifier();
  if (!purifier) {
    return escapeHtml(source);
  }
  const rawHtml = options?.inline
    ? (markdownParser.parseInline(source) as string)
    : (markdownParser.parse(source) as string);
  return purifier.sanitize(rawHtml, SANITIZE_CONFIG);
}
