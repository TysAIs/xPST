/*
 * xPST service worker — shell-only cache.
 *
 * The rule this file exists to keep (docs/MVP-CUT.md §3 M2): the cache holds
 * the app SHELL and nothing else. A pending post must never be served from
 * cache as if it were published, so the engine's data surface — /api/*,
 * /health, /state, /metrics, /bio, /webhook/*, /oauth/* — is never
 * intercepted and never written to a cache. Those requests fall straight
 * through to the network, and a killed network during publish recovers to the
 * engine's true state on reopen because the next read is a real request.
 *
 * What IS cached:
 *   - the shell document (index.html), network-first with a cached fallback
 *     for offline launches;
 *   - the hashed build assets under /assets/ (immutable by content hash),
 *     cache-first;
 *   - the manifest, icons and favicon listed in SHELL_PRECACHE.
 *
 * Bump SHELL_CACHE when the precache list or the caching strategy changes;
 * activate deletes every older xpst-* cache.
 */

const SHELL_CACHE = "xpst-shell-v1";

const SHELL_PRECACHE = [
  "/",
  "/index.html",
  "/manifest.webmanifest",
  "/favicon.png",
  "/apple-touch-icon.png",
  "/icons/icon-192.png",
  "/icons/icon-512.png",
  "/icons/icon-maskable-512.png",
];

// The engine's data surface. Never intercepted, never cached.
const NEVER_CACHE_PATHS = ["/health", "/state", "/metrics", "/bio", "/bio/edit"];
const NEVER_CACHE_PREFIXES = ["/api/", "/webhook/", "/oauth/"];

function isNeverCached(pathname) {
  if (NEVER_CACHE_PATHS.includes(pathname)) return true;
  return NEVER_CACHE_PREFIXES.some((prefix) => pathname.startsWith(prefix));
}

function isShellAsset(pathname) {
  if (isNeverCached(pathname)) return false;
  if (pathname === "/" || pathname === "/index.html") return true;
  if (pathname.startsWith("/assets/")) return true;
  return SHELL_PRECACHE.includes(pathname);
}

// Hashed build assets referenced by the shell document (script src, stylesheet
// href). Fonts referenced from the CSS are picked up by the runtime handler.
function assetUrlsFromHtml(html) {
  const urls = new Set();
  const pattern = /(?:src|href)="(\/assets\/[^"]+)"/g;
  let match;
  while ((match = pattern.exec(html)) !== null) urls.add(match[1]);
  return [...urls];
}

async function precacheShell() {
  const cache = await caches.open(SHELL_CACHE);
  await cache.addAll(SHELL_PRECACHE);
  try {
    const response = await fetch("/index.html", { cache: "no-store" });
    if (!response || !response.ok) return;
    const html = await response.text();
    await Promise.all(assetUrlsFromHtml(html).map((url) => cache.add(url).catch(() => undefined)));
  } catch {
    // The static list is already cached; a failed asset discovery is retried
    // by the runtime handler on the next load.
  }
}

async function networkFirstShell(request) {
  const cache = await caches.open(SHELL_CACHE);
  try {
    const response = await fetch(request);
    if (response && response.ok) {
      const url = new URL(request.url);
      if (url.pathname === "/" || url.pathname === "/index.html") {
        cache.put("/index.html", response.clone());
      }
    }
    return response;
  } catch {
    const cached = (await cache.match("/index.html")) || (await cache.match("/"));
    if (cached) return cached;
    return new Response("xPST is offline and the app shell has not been cached yet.", {
      status: 503,
      headers: { "Content-Type": "text/plain; charset=utf-8" },
    });
  }
}

async function cacheFirstShell(request) {
  const cache = await caches.open(SHELL_CACHE);
  const cached = await cache.match(request);
  if (cached) return cached;
  const response = await fetch(request);
  if (response && response.ok && response.type === "basic") {
    cache.put(request, response.clone());
  }
  return response;
}

self.addEventListener("install", (event) => {
  event.waitUntil(precacheShell().then(() => self.skipWaiting()));
});

self.addEventListener("activate", (event) => {
  event.waitUntil(
    (async () => {
      const keys = await caches.keys();
      await Promise.all(
        keys
          .filter((key) => key.startsWith("xpst-") && key !== SHELL_CACHE)
          .map((key) => caches.delete(key))
      );
      await self.clients.claim();
    })()
  );
});

self.addEventListener("fetch", (event) => {
  const request = event.request;
  if (request.method !== "GET") return;
  const url = new URL(request.url);
  if (url.origin !== self.location.origin) return;
  // The data surface is never intercepted: no respondWith, no cache read, no
  // cache write. The browser goes straight to the engine.
  if (isNeverCached(url.pathname)) return;
  if (request.mode === "navigate") {
    event.respondWith(networkFirstShell(request));
    return;
  }
  if (isShellAsset(url.pathname)) {
    event.respondWith(cacheFirstShell(request));
  }
});
