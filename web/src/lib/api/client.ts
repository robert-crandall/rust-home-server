import createClient from "openapi-fetch";
import type { components, paths } from "./schema";

const baseUrl = typeof window !== "undefined" ? window.location.origin : "";

/**
 * Shared typed API client generated from docs/openapi.json.
 * Same-origin session cookies accompany browser requests automatically.
 * `redirect: "manual"` lets callers distinguish a Cloudflare Access login
 * redirect (`response.type === "opaqueredirect"`) from an offline network error.
 */
export const api = createClient<paths>({
  baseUrl,
  redirect: "manual",
  fetch: (request) => globalThis.fetch(request),
});

export type ApiFailureKind =
  | "cf_access"
  | "unauthorized"
  | "offline"
  | "server_error"
  | "client_error";

export function isCloudflareAccessRedirect(response: Response | undefined): boolean {
  if (!response) return false;
  return (
    response.type === "opaqueredirect" ||
    (response.status >= 300 && response.status < 400)
  );
}

export function classifyApiFailure(
  response: Response | undefined,
): ApiFailureKind {
  if (isCloudflareAccessRedirect(response)) return "cf_access";
  if (!response) return "offline";
  if (response.status === 401) return "unauthorized";
  if (
    response.status >= 500 ||
    response.status === 408 ||
    response.status === 425 ||
    response.status === 429
  ) {
    return "server_error";
  }
  return "client_error";
}

export type User = components["schemas"]["User"];
export type AppInfo = components["schemas"]["AppInfo"];
export type ApiToken = components["schemas"]["ApiToken"];
export type CreatedApiToken = components["schemas"]["CreatedApiToken"];
export type LoginRequest = components["schemas"]["LoginRequest"];
export type RegisterRequest = components["schemas"]["RegisterRequest"];
