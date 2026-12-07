import { createHash } from "node:crypto";
import { readdirSync, readFileSync } from "node:fs";
import { resolve } from "node:path";
import { svelte } from "@sveltejs/vite-plugin-svelte";
import tailwindcss from "@tailwindcss/vite";
import { transformWithOxc, type Plugin } from "vite";
import { defineConfig } from "vitest/config";

const apiTarget = process.env.VITE_API_ORIGIN ?? "http://127.0.0.1:8080";

function offlineServiceWorkerPlugin(): Plugin {
  return {
    name: "home-app-offline-sw",
    apply: "build",
    enforce: "post",
    async generateBundle(_options, bundle) {
      const publicDir = resolve(import.meta.dirname, "public");
      const swCorePath = resolve(import.meta.dirname, "src/lib/offline/sw-core.ts");
      const swCoreTs = readFileSync(swCorePath, "utf8");

      const hash = createHash("sha256");
      hash.update("sw-core.ts\0");
      hash.update(swCoreTs);

      const precacheEntries: Array<{ url: string; bytes: Uint8Array }> = [];

      for (const [fileName, output] of Object.entries(bundle)) {
        if (fileName === "sw.js" || fileName.endsWith(".map")) continue;
        const content =
          output.type === "chunk"
            ? Buffer.from(output.code, "utf8")
            : typeof output.source === "string"
              ? Buffer.from(output.source, "utf8")
              : Buffer.from(output.source);
        precacheEntries.push({ url: `/${fileName}`, bytes: content });
      }

      for (const entry of readdirSync(publicDir, { withFileTypes: true })) {
        if (!entry.isFile() || entry.name.startsWith(".") || entry.name === "sw.js") {
          continue;
        }
        const bytes = readFileSync(resolve(publicDir, entry.name));
        precacheEntries.push({ url: `/${entry.name}`, bytes });
      }

      precacheEntries.sort((a, b) => a.url.localeCompare(b.url));
      const precacheIntegrity: Record<string, string> = {};
      for (const item of precacheEntries) {
        hash.update(`\0${item.url}\0`);
        hash.update(item.bytes);
        precacheIntegrity[item.url] = createHash("sha256")
          .update(item.bytes)
          .digest("hex");
      }

      const buildHash = hash.digest("hex").slice(0, 16);
      const precacheUrls = precacheEntries.map((item) => item.url);

      const transformed = await transformWithOxc(swCoreTs, swCorePath, {
        lang: "ts",
        target: "es2022",
      });
      const classicCore = transformed.code.replace(/^\s*export\s+/gm, "");

      const swSource = [
        `"use strict";`,
        `(() => {`,
        `const BUILD_HASH = ${JSON.stringify(buildHash)};`,
        `const PRECACHE_URLS = ${JSON.stringify(precacheUrls)};`,
        `const PRECACHE_INTEGRITY = ${JSON.stringify(precacheIntegrity)};`,
        `const CACHE_PREFIX = "home-app-shell-";`,
        classicCore,
        `const handlers = createServiceWorkerHandlers({`,
        `  cachePrefix: CACHE_PREFIX,`,
        `  buildHash: BUILD_HASH,`,
        `  precacheUrls: PRECACHE_URLS,`,
        `  precacheIntegrity: PRECACHE_INTEGRITY,`,
        `  origin: self.location.origin,`,
        `});`,
        `self.addEventListener("install", (event) => {`,
        `  event.waitUntil(handlers.handleInstall(self.caches, self.fetch.bind(self)));`,
        `});`,
        `self.addEventListener("activate", (event) => {`,
        `  event.waitUntil(handlers.handleActivate(self.caches, self.clients));`,
        `});`,
        `self.addEventListener("fetch", (event) => {`,
        `  const responsePromise = handlers.resolveFetch(event.request, self.caches, self.fetch.bind(self));`,
        `  if (responsePromise) event.respondWith(responsePromise);`,
        `});`,
        `self.addEventListener("message", (event) => {`,
        `  handlers.handleMessage(event.data, () => self.skipWaiting());`,
        `});`,
        `self.addEventListener("push", (event) => {`,
        `  event.waitUntil(handlers.handlePush(event.data, self.registration));`,
        `});`,
        `self.addEventListener("notificationclick", (event) => {`,
        `  event.waitUntil(handlers.handleNotificationClick(event.notification, self.clients));`,
        `});`,
        `})();`,
        ``,
      ].join("\n");

      this.emitFile({
        type: "asset",
        fileName: "sw.js",
        source: swSource,
      });
    },
  };
}

export default defineConfig({
  resolve: {
    conditions: process.env.VITEST ? ["browser"] : undefined,
  },
  plugins: [tailwindcss(), svelte(), offlineServiceWorkerPlugin()],
  build: {
    outDir: "build",
    emptyOutDir: true,
    target: "es2022",
  },
  server: {
    port: 5173,
    strictPort: true,
    proxy: {
      "/api": {
        target: apiTarget,
        changeOrigin: false,
      },
      "/healthz": {
        target: apiTarget,
        changeOrigin: false,
      },
    },
  },
  test: {
    environment: "jsdom",
    setupFiles: ["./src/test-setup.ts"],
  },
});
