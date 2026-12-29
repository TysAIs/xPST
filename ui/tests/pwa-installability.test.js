// PWA installability contracts (docs/MVP-CUT.md §3 M2).
//
// The rules protected here:
//   * the manifest is valid JSON with the fields a browser needs to install,
//     and every icon it names exists at the declared size;
//   * index.html links the manifest, theme-color and apple-touch metadata;
//   * the service worker caches the SHELL ONLY — its cache list contains no
//     /api/ path, and its fetch handler never intercepts or caches the engine's
//     data surface (/api/*, /health, /state), so a pending post can never be
//     served from cache as if it were published;
//   * the install affordance is gated on a secure context and says
//     "Installable over HTTPS" over LAN HTTP instead of hiding the button;
//   * the iOS share limitation is stated, with file picker + clipboard offered.

import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { test } from "node:test";
import vm from "node:vm";

import {
  SERVICE_WORKER_URL,
  installAffordance,
  isIos,
  isStandalone,
  registerServiceWorker,
  shareCapability,
} from "../src/lib/pwa.js";

const UI_ROOT = resolve(import.meta.dirname, "..");

async function text(path) {
  return readFile(join(UI_ROOT, path), "utf8");
}

function pngSize(buffer) {
  assert.equal(buffer.subarray(0, 8).toString("hex"), "89504e470d0a1a0a", "not a PNG");
  return { width: buffer.readUInt32BE(16), height: buffer.readUInt32BE(20) };
}

// ── Manifest and icons ───────────────────────────────────────────────────

test("the manifest parses and declares the install fields", async () => {
  const manifest = JSON.parse(await text("public/manifest.webmanifest"));
  assert.equal(manifest.name, "xPST");
  assert.equal(manifest.short_name, "xPST");
  assert.equal(manifest.start_url, "/");
  assert.equal(manifest.scope, "/");
  assert.equal(manifest.display, "standalone");
  assert.match(manifest.background_color, /^#[0-9a-f]{6}$/i);
  assert.match(manifest.theme_color, /^#[0-9a-f]{6}$/i);
  assert.ok(Array.isArray(manifest.icons) && manifest.icons.length >= 3);
  const sizes = manifest.icons.map((icon) => `${icon.sizes}:${icon.purpose ?? "any"}`);
  assert.ok(sizes.includes("192x192:any"), "missing 192x192 any icon");
  assert.ok(sizes.includes("512x512:any"), "missing 512x512 any icon");
  assert.ok(sizes.includes("512x512:maskable"), "missing 512x512 maskable icon");
  for (const icon of manifest.icons) {
    assert.equal(icon.type, "image/png");
    assert.ok(icon.src.startsWith("/"), `${icon.src} must be an absolute app path`);
  }
});

test("every manifest icon exists at its declared size", async () => {
  const manifest = JSON.parse(await text("public/manifest.webmanifest"));
  for (const icon of manifest.icons) {
    const bytes = await readFile(join(UI_ROOT, "public", icon.src.replace(/^\//, "")));
    const { width, height } = pngSize(bytes);
    assert.equal(`${width}x${height}`, icon.sizes, `${icon.src} is ${width}x${height}`);
  }
});

test("the apple-touch icon exists at 180x180", async () => {
  const bytes = await readFile(join(UI_ROOT, "public/apple-touch-icon.png"));
  assert.deepEqual(pngSize(bytes), { width: 180, height: 180 });
});

// ── index.html metadata ──────────────────────────────────────────────────

test("index.html links the manifest, theme-color and apple-touch metadata", async () => {
  const html = await text("index.html");
  assert.match(html, /<link rel="manifest" href="\/manifest\.webmanifest" \/>/);
  assert.match(html, /<meta name="theme-color" content="#f5f7fa" media="\(prefers-color-scheme: light\)" \/>/);
  assert.match(html, /<meta name="theme-color" content="#111318" media="\(prefers-color-scheme: dark\)" \/>/);
  assert.match(html, /<link rel="apple-touch-icon" sizes="180x180" href="\/apple-touch-icon\.png" \/>/);
  assert.match(html, /<meta name="apple-mobile-web-app-capable" content="yes" \/>/);
  assert.match(html, /<meta name="apple-mobile-web-app-title" content="xPST" \/>/);
  assert.match(html, /<meta name="apple-mobile-web-app-status-bar-style" content="default" \/>/);
});

// ── Service worker: shell only ───────────────────────────────────────────

test("the service worker cache list contains no API or engine data path", async () => {
  const sw = await text("public/sw.js");
  const listMatch = sw.match(/const SHELL_PRECACHE = \[([\s\S]*?)\];/);
  assert.ok(listMatch, "SHELL_PRECACHE list not found");
  const entries = [...listMatch[1].matchAll(/"([^"]+)"/g)].map((match) => match[1]);
  assert.ok(entries.length > 0);
  for (const entry of entries) {
    assert.doesNotMatch(entry, /^\/api(\/|$)/, `${entry} is an API path in the shell cache`);
    assert.ok(!["/health", "/state", "/metrics", "/bio"].includes(entry), `${entry} is engine data`);
  }
  assert.match(sw, /const SHELL_CACHE = "xpst-shell-v\d+";/, "cache version constant missing");
  assert.match(sw, /caches\.delete\(key\)/, "activate must delete old caches");
});

test("the fetch handler never intercepts or caches the engine data surface", async () => {
  const sw = await text("public/sw.js");
  // The guard runs before any respondWith/cache call in the fetch listener.
  const fetchHandler = sw.slice(sw.indexOf('self.addEventListener("fetch"'));
  const guardAt = fetchHandler.indexOf("if (isNeverCached(url.pathname)) return;");
  const respondAt = fetchHandler.indexOf("event.respondWith(");
  assert.ok(guardAt > 0, "fetch handler has no never-cache guard");
  assert.ok(respondAt > guardAt, "respondWith must come after the never-cache guard");
  assert.match(sw, /const NEVER_CACHE_PREFIXES = \["\/api\/", "\/webhook\/", "\/oauth\/"\];/);
  assert.match(sw, /const NEVER_CACHE_PATHS = \["\/health", "\/state", "\/metrics", "\/bio", "\/bio\/edit"\];/);
});

// Execute the worker in a sandbox to prove the behaviour, not just the text.
function loadWorker() {
  const listeners = {};
  const store = new Map();
  const caches = {
    async open(name) {
      if (!store.has(name)) store.set(name, new Map());
      const bucket = store.get(name);
      return {
        async addAll(urls) {
          for (const url of urls) bucket.set(url, { ok: true, body: `cached:${url}` });
        },
        async add(url) {
          bucket.set(url, { ok: true, body: `cached:${url}` });
        },
        async put(request, response) {
          bucket.set(typeof request === "string" ? request : request.url, response);
        },
        async match(request) {
          return bucket.get(typeof request === "string" ? request : request.url);
        },
      };
    },
    async keys() {
      return [...store.keys()];
    },
    async delete(name) {
      return store.delete(name);
    },
  };
  const fetched = [];
  const context = {
    URL,
    Response: class Response {
      constructor(body, init = {}) {
        this.body = body;
        this.status = init.status ?? 200;
        this.ok = this.status < 400;
        this.type = "basic";
      }
      clone() {
        return this;
      }
      async text() {
        return String(this.body);
      }
    },
    caches,
    fetch: async (request) => {
      const url = typeof request === "string" ? request : request.url;
      fetched.push(url);
      return { ok: true, status: 200, type: "basic", body: `net:${url}`, clone() { return this; }, async text() { return "<html></html>"; } };
    },
    self: {
      location: { origin: "https://xpst.example.test" },
      addEventListener(type, handler) {
        listeners[type] = handler;
      },
      skipWaiting: async () => undefined,
      clients: { claim: async () => undefined },
    },
  };
  context.self.self = context.self;
  return { context, listeners, store, fetched };
}

test("a fetch for /api/* is not intercepted and writes nothing to any cache", async () => {
  const sw = await text("public/sw.js");
  const { context, listeners, store } = loadWorker();
  vm.runInNewContext(sw, context);
  assert.ok(listeners.fetch, "no fetch listener registered");
  for (const path of ["/api/plans/plan_1/readback", "/api/plans/plan_1/publish", "/health", "/state"]) {
    let responded = false;
    listeners.fetch({
      request: { method: "GET", url: `https://xpst.example.test${path}`, mode: "cors" },
      respondWith() {
        responded = true;
      },
    });
    assert.equal(responded, false, `${path} must fall through to the network`);
  }
  for (const bucket of store.values()) {
    for (const key of bucket.keys()) {
      assert.doesNotMatch(String(key), /\/api\/|\/health|\/state/, `cached data path ${key}`);
    }
  }
});

test("a shell asset is served cache-first and a navigation is network-first", async () => {
  const sw = await text("public/sw.js");
  const { context, listeners, store } = loadWorker();
  vm.runInNewContext(sw, context);
  let assetResponse = null;
  listeners.fetch({
    request: { method: "GET", url: "https://xpst.example.test/assets/index-abc123.js", mode: "cors" },
    respondWith(promise) {
      assetResponse = promise;
    },
  });
  assert.ok(assetResponse, "shell asset was not intercepted");
  await assetResponse;
  const bucket = store.get("xpst-shell-v1");
  assert.ok(bucket.has("https://xpst.example.test/assets/index-abc123.js"), "shell asset not cached");

  let navResponse = null;
  listeners.fetch({
    request: { method: "GET", url: "https://xpst.example.test/", mode: "navigate" },
    respondWith(promise) {
      navResponse = promise;
    },
  });
  assert.ok(navResponse, "navigation was not intercepted");
  await navResponse;
});

test("activate deletes older xpst caches and keeps the current one", async () => {
  const sw = await text("public/sw.js");
  const { context, listeners, store } = loadWorker();
  store.set("xpst-shell-v0", new Map());
  store.set("xpst-shell-v1", new Map());
  store.set("unrelated-cache", new Map());
  vm.runInNewContext(sw, context);
  let pending = null;
  listeners.activate({ waitUntil(promise) { pending = promise; } });
  await pending;
  assert.equal(store.has("xpst-shell-v0"), false, "old shell cache survived activate");
  assert.equal(store.has("xpst-shell-v1"), true, "current shell cache was deleted");
  assert.equal(store.has("unrelated-cache"), true, "a non-xpst cache was deleted");
});

// ── Registration and install affordance ──────────────────────────────────

test("the service worker is registered in production builds only", async () => {
  const main = await text("src/main.js");
  assert.match(main, /registerServiceWorker\(\{/);
  assert.match(main, /isProduction: import\.meta\.env\.PROD/);
  assert.equal(SERVICE_WORKER_URL, "/sw.js");

  let registered = null;
  const navigatorObject = {
    serviceWorker: {
      register(url, options) {
        registered = { url, options };
        return Promise.resolve({});
      },
    },
  };
  const windowObject = { isSecureContext: true };
  assert.equal(registerServiceWorker({ isProduction: false, navigatorObject, windowObject }), null);
  assert.equal(registered, null, "dev build must not register a worker");
  assert.equal(registerServiceWorker({ isProduction: true, navigatorObject, windowObject: { isSecureContext: false } }), null);
  assert.equal(registered, null, "insecure context must not register a worker");
  assert.equal(registerServiceWorker({ isProduction: true, shell: true, navigatorObject, windowObject }), null);
  assert.equal(registered, null, "the desktop shell must not register a worker");
  registerServiceWorker({ isProduction: true, navigatorObject, windowObject });
  assert.deepEqual(registered, { url: "/sw.js", options: { scope: "/" } });
});

test("the install affordance is gated on a secure context and says so over HTTP", () => {
  const insecure = installAffordance({ secureContext: false });
  assert.equal(insecure.kind, "https-required");
  assert.equal(insecure.label, "Installable over HTTPS");
  assert.match(insecure.detail, /HTTPS/);

  const prompt = installAffordance({ secureContext: true, promptAvailable: true });
  assert.equal(prompt.kind, "prompt");
  assert.equal(prompt.label, "Install xPST");

  const ios = installAffordance({ secureContext: true, ios: true });
  assert.equal(ios.kind, "ios-manual");
  assert.equal(ios.label, "Add to Home Screen");
  assert.ok(ios.steps.some((step) => /Add to Home Screen/.test(step)));

  const installed = installAffordance({ secureContext: true, standalone: true });
  assert.equal(installed.kind, "installed");

  const shell = installAffordance({ secureContext: true, shell: true });
  assert.equal(shell.kind, "installed");
  assert.match(shell.detail, /desktop app/);

  const unavailable = installAffordance({ secureContext: true });
  assert.equal(unavailable.kind, "unavailable");
});

test("the iOS share limitation is stated and file picker + clipboard are offered", () => {
  const ios = shareCapability({ ios: true });
  assert.equal(ios.shareTarget, false);
  assert.match(ios.detail, /iOS does not let a web app receive shares/);
  assert.match(ios.label, /File picker and clipboard/);
  const other = shareCapability({ ios: false });
  assert.equal(other.shareTarget, false);
  assert.match(other.label, /File picker and clipboard/);
});

test("isIos recognises iPhone, iPad and iPadOS desktop-mode user agents", () => {
  assert.equal(isIos({ userAgent: "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X)" }), true);
  assert.equal(isIos({ userAgent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)", maxTouchPoints: 5 }), true);
  assert.equal(isIos({ userAgent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)", maxTouchPoints: 0 }), false);
  assert.equal(isIos({ userAgent: "Mozilla/5.0 (Linux; Android 14)" }), false);
});

test("isStandalone reads display-mode and the iOS navigator flag", () => {
  assert.equal(isStandalone({ matchMedia: () => ({ matches: true }) }), true);
  assert.equal(isStandalone({ matchMedia: () => ({ matches: false }), navigator: { standalone: true } }), true);
  assert.equal(isStandalone({ matchMedia: () => ({ matches: false }), navigator: {} }), false);
  assert.equal(isStandalone(null), false);
});

test("the About page and the phone screen render the install affordance", async () => {
  const about = await text("src/pages/About.svelte");
  assert.match(about, /import InstallCard from "\.\.\/lib\/components\/InstallCard\.svelte"/);
  assert.match(about, /<InstallCard \/>/);
  const card = await text("src/lib/components/InstallCard.svelte");
  assert.match(card, /installAffordance\(/);
  assert.match(card, /beforeinstallprompt/);
  assert.match(card, /Web Share Target/);
  const phone = await text("src/pages/Phone.svelte");
  assert.match(phone, /installAffordance\(/);
  assert.match(phone, /Paste caption/);
  assert.match(phone, /navigator\.clipboard\.readText\(\)/);
});
