// PWA installability and service-worker registration (docs/MVP-CUT.md §3 M2).
//
// Two honest limits this module encodes rather than hides:
//
//   * Installability is a TLS property. A service worker and the install
//     prompt only exist in a secure context (HTTPS or localhost). Over LAN
//     HTTP the UI says "installable over HTTPS" instead of silently hiding
//     the button, so the operator knows why there is nothing to tap.
//   * iOS "Add to Home Screen" works with a manifest and apple-touch metadata,
//     but WebKit has no Web Share Target: sharing from another app into xPST
//     is not possible in a PWA. The UI offers the file picker and the
//     clipboard instead of pretending a share sheet will arrive.
//
// Everything here is pure and takes its environment as arguments so the node
// contract tests can exercise every branch without a browser.

export const SERVICE_WORKER_URL = "/sw.js";

/** True when the page is running as an installed standalone app. */
export function isStandalone(windowObject = globalThis.window) {
  if (!windowObject) return false;
  if (windowObject.matchMedia) {
    try {
      if (windowObject.matchMedia("(display-mode: standalone)").matches) return true;
    } catch {
      /* matchMedia can be unavailable in a stripped webview */
    }
  }
  return windowObject.navigator?.standalone === true;
}

/** True on iOS/iPadOS, where beforeinstallprompt never fires. */
export function isIos(navigatorObject = globalThis.navigator) {
  const ua = String(navigatorObject?.userAgent ?? "");
  if (/iPad|iPhone|iPod/.test(ua)) return true;
  // iPadOS 13+ reports a desktop Mac user agent but has touch points.
  return /Macintosh/.test(ua) && Number(navigatorObject?.maxTouchPoints ?? 0) > 1;
}

/**
 * The install affordance for this browser.
 *
 * Returns one of:
 *   { kind: "installed" }      already running standalone, or inside the desktop shell
 *   { kind: "prompt", label }  secure context + beforeinstallprompt captured
 *   { kind: "ios-manual", label, steps }  iOS: Add to Home Screen by hand
 *   { kind: "https-required", label, detail }  insecure context (LAN HTTP)
 *   { kind: "unavailable", label, detail }     secure, but the browser offers no prompt
 */
export function installAffordance({
  secureContext = false,
  standalone = false,
  ios = false,
  promptAvailable = false,
  shell = false,
} = {}) {
  if (shell) {
    return { kind: "installed", label: "Installed", detail: "xPST is running as the desktop app." };
  }
  if (standalone) {
    return { kind: "installed", label: "Installed", detail: "xPST is running as an installed app." };
  }
  if (!secureContext) {
    return {
      kind: "https-required",
      label: "Installable over HTTPS",
      detail:
        "This page is served over plain HTTP, so the browser will not install it or run its service worker. Open xPST over HTTPS (a tunnel or tailnet address) to install it.",
    };
  }
  if (ios) {
    return {
      kind: "ios-manual",
      label: "Add to Home Screen",
      detail: "On iPhone and iPad, install from Safari's Share menu: Add to Home Screen.",
      steps: ["Tap Share", "Choose Add to Home Screen", "Tap Add"],
    };
  }
  if (promptAvailable) {
    return { kind: "prompt", label: "Install xPST", detail: "Install xPST as an app on this device." };
  }
  return {
    kind: "unavailable",
    label: "Install from the browser menu",
    detail: "This browser has no install prompt; use its menu to install or add xPST to your home screen.",
  };
}

/**
 * How a file gets into xPST from another app on this device.
 *
 * A PWA cannot register a Web Share Target on iOS (WebKit does not implement
 * it), so the honest answer there is the file picker plus the clipboard.
 */
export function shareCapability({ ios = false } = {}) {
  if (ios) {
    return {
      shareTarget: false,
      label: "File picker and clipboard",
      detail:
        "iOS does not let a web app receive shares from other apps. Copy the caption and pick the video with the file picker instead.",
    };
  }
  return {
    shareTarget: false,
    label: "File picker and clipboard",
    detail: "Pick the video with the file picker and paste the caption from the clipboard.",
  };
}

/**
 * Register the shell-only service worker, in production builds only.
 *
 * Dev (`vite`) keeps HMR and must never be served a cached shell, an insecure
 * context cannot register a worker at all, and the desktop shell is already an
 * installed app whose engine port changes every launch (a new origin each
 * time, so a worker there would only accumulate orphaned caches). Returns the
 * registration promise, or null when registration was skipped.
 */
export function registerServiceWorker({
  isProduction = false,
  shell = false,
  navigatorObject = globalThis.navigator,
  windowObject = globalThis.window,
} = {}) {
  if (!isProduction) return null;
  if (shell) return null;
  if (!navigatorObject || !("serviceWorker" in navigatorObject)) return null;
  if (!windowObject?.isSecureContext) return null;
  try {
    return navigatorObject.serviceWorker.register(SERVICE_WORKER_URL, { scope: "/" });
  } catch {
    return null;
  }
}
