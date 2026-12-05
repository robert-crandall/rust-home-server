import createClient from "openapi-fetch";
import type { components, paths } from "./schema";

const baseUrl = typeof window !== "undefined" ? window.location.origin : "";

const CF_ACCESS_REDIRECT_HEADER = "x-cf-access-redirect";

/**
 * Shared typed API client generated from docs/openapi.json.
 * Same-origin session cookies accompany browser requests automatically.
 * `redirect: "manual"` plus response normalization converts Cloudflare Access
 * login redirects (`opaqueredirect`) into a non-empty error body so callers
 * checking `if (error)` never mistake an expired Access session for success.
 */
export const api = createClient<paths>({
  baseUrl,
  redirect: "manual",
  fetch: (request) => globalThis.fetch(request),
});

api.use({
  onResponse({ response }) {
    if (isCloudflareAccessRedirect(response)) {
      return new Response(
        JSON.stringify({
          error: "Session expired. Sign in again to continue.",
        }),
        {
          status: 503,
          headers: {
            "Content-Type": "application/json",
            [CF_ACCESS_REDIRECT_HEADER]: "1",
          },
        },
      );
    }
    return response;
  },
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
    response.headers.get(CF_ACCESS_REDIRECT_HEADER) === "1" ||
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
export type UpdateMeRequest = components["schemas"]["UpdateMeRequest"];
export type UploadedFile = components["schemas"]["UploadedFile"];
export type VapidPublicKeyResponse = components["schemas"]["VapidPublicKeyResponse"];
export type PushSubscriptionItem = components["schemas"]["PushSubscriptionItem"];
export type SubscribePushRequest = components["schemas"]["SubscribePushRequest"];
export type UnsubscribePushRequest = components["schemas"]["UnsubscribePushRequest"];
export type PushTestResponse = components["schemas"]["PushTestResponse"];
